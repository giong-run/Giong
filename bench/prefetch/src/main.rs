//! Many live tasks or connections on one worker, woken in the order their
//! events come in: the cost of each wake-up and poll once the tasks no
//! longer fit in the core's caches (see bench/prefetch.sh).
//!
//! `bench-prefetch tasks <giong|tokio> <tasks>`: that many tasks wait on a
//! wake-up each; every round wakes all of them in a new random order (as
//! completions arrive) and waits until each has run once. Each task keeps
//! 4 KiB of state and touches two cache lines of it per poll, as a
//! connection's parser would. Prints `runtime,tasks,rounds,ns_per_poll`
//! (the mean of the rounds after the first).
//!
//! `bench-prefetch idle <giong|tokio> <tasks>`: that many tasks, each polled
//! once and then waiting for ever with nothing of its own (their handles
//! dropped, as a server's connection tasks are). Prints
//! `runtime,tasks,heap_bytes_per_task`: what the allocator has handed out
//! once they all wait, less what it had before the first spawn, by glibc's
//! count (chunk headers included; the task table and the run queue the
//! spawns grew are in it).
//!
//! `bench-prefetch server <ports> <secs>` and
//! `bench-prefetch client <ports> <conns>`: a giong echo server on one
//! worker and a giong client on two, `conns` connections doing 32-byte
//! request/response over loopback. The server prints
//! `rps,user_ns,sys_ns` per request over `secs` seconds after a warm-up.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// Polls, total, that a `tasks` run aims for (at least 3 rounds).
const POLLS: usize = 20_000_000;

/// [`POLLS`], or `BENCH_PREFETCH_POLLS`: a run short enough for a cache
/// simulation (callgrind), where two runs of different lengths are
/// subtracted so that start-up and the spawns cancel out.
fn polls() -> usize {
    std::env::var("BENCH_PREFETCH_POLLS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(POLLS)
}

struct Shared {
    wakers: RefCell<Vec<Option<Waker>>>,
    polled: Cell<usize>,
    round: Cell<u64>,
}

/// Pending until the round moves past `seen`.
struct NextRound<'a> {
    shared: &'a Shared,
    id: usize,
    seen: u64,
}

impl Future for NextRound<'_> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.shared.round.get() != self.seen {
            return Poll::Ready(());
        }
        let mut wakers = self.shared.wakers.borrow_mut();
        match &mut wakers[self.id] {
            Some(w) if w.will_wake(cx.waker()) => {}
            slot => *slot = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

fn xorshift(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

/// One task: waits for each round, then touches its state.
async fn task(shared: Rc<Shared>, id: usize) {
    let mut state = [0u8; 4096];
    let mut seen = 0;
    loop {
        NextRound {
            shared: &shared,
            id,
            seen,
        }
        .await;
        seen = shared.round.get();
        state[0] = state[0].wrapping_add(1);
        state[4095] ^= state[0];
        std::hint::black_box(&state);
        shared.polled.set(shared.polled.get() + 1);
    }
}

/// The driving loop, the same on both runtimes: `spawn` starts a task,
/// `yield_now` lets the others run.
async fn drive<S, Y, F>(n: usize, spawn: S, yield_now: Y) -> f64
where
    S: Fn(Rc<Shared>, usize),
    Y: Fn() -> F,
    F: Future<Output = ()>,
{
    let shared = Rc::new(Shared {
        wakers: RefCell::new((0..n).map(|_| None).collect()),
        polled: Cell::new(0),
        round: Cell::new(0),
    });
    for id in 0..n {
        // Something else allocated between tasks, as on a server, so that
        // their memory is not one contiguous run.
        std::mem::forget(vec![0u8; (id * 7919) % 300]);
        spawn(shared.clone(), id);
    }
    while shared.wakers.borrow().iter().any(Option::is_none) {
        yield_now().await;
    }
    let rounds = (polls() / n).max(3);
    let mut order: Vec<usize> = (0..n).collect();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let (mut total, mut counted) = (0.0, 0);
    for round in 0..rounds {
        for i in (1..n).rev() {
            let j = (xorshift(&mut seed) % (i as u64 + 1)) as usize;
            order.swap(i, j);
        }
        let start = Instant::now();
        shared.polled.set(0);
        shared.round.set(shared.round.get() + 1);
        {
            let wakers = shared.wakers.borrow();
            for &i in &order {
                wakers[i].as_ref().unwrap().wake_by_ref();
            }
        }
        while shared.polled.get() < n {
            yield_now().await;
        }
        if round > 0 {
            total += start.elapsed().as_nanos() as f64 / n as f64;
            counted += 1;
        }
    }
    total / counted as f64
}

fn tasks(runtime: &str, n: usize) {
    let ns = match runtime {
        "giong" => giong::block_on(drive(
            n,
            |s, id| drop(giong::spawn(task(s, id))),
            giong::yield_now,
        )),
        "tokio" => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime");
            let local = tokio::task::LocalSet::new();
            local.block_on(
                &rt,
                drive(
                    n,
                    |s, id| drop(tokio::task::spawn_local(task(s, id))),
                    tokio::task::yield_now,
                ),
            )
        }
        other => panic!("unknown runtime {other}"),
    };
    let rounds = (polls() / n).max(3);
    println!("{runtime},{n},{rounds},{ns:.1}");
    // The tasks never end; leave without dropping a million of them.
    std::process::exit(0);
}

/// Bytes the allocator has handed out, with its chunk headers and what it
/// mapped for large blocks (glibc; 0 elsewhere).
fn heap_in_use() -> usize {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: mallinfo2 only reads the allocator's counters.
        let info = unsafe { libc::mallinfo2() };
        info.uordblks + info.hblkhd
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    0
}

/// One idle task: says it was polled, then waits for ever.
async fn idle_task(polled: Rc<Cell<usize>>) {
    polled.set(polled.get() + 1);
    drop(polled);
    std::future::pending::<()>().await
}

/// Spawns `n` idle tasks and waits until each was polled: heap bytes per
/// task.
async fn idle_tasks<Y, YF>(n: usize, spawn: impl Fn(Rc<Cell<usize>>), yield_now: Y) -> f64
where
    Y: Fn() -> YF,
    YF: Future<Output = ()>,
{
    let polled = Rc::new(Cell::new(0));
    let before = heap_in_use();
    for _ in 0..n {
        spawn(polled.clone());
    }
    while polled.get() < n {
        yield_now().await;
    }
    (heap_in_use() - before) as f64 / n as f64
}

fn idle(runtime: &str, n: usize) {
    let bytes = match runtime {
        "giong" => giong::block_on(idle_tasks(
            n,
            |p| drop(giong::spawn(idle_task(p))),
            giong::yield_now,
        )),
        "tokio" => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime");
            let local = tokio::task::LocalSet::new();
            local.block_on(
                &rt,
                idle_tasks(
                    n,
                    |p| drop(tokio::task::spawn_local(idle_task(p))),
                    tokio::task::yield_now,
                ),
            )
        }
        other => panic!("unknown runtime {other}"),
    };
    println!("{runtime},{n},{bytes:.1}");
    // The tasks never end; leave without dropping them.
    std::process::exit(0);
}

fn rusage() -> (f64, f64) {
    // SAFETY: getrusage only writes into the struct we pass.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let t = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    (t(ru.ru_utime), t(ru.ru_stime))
}

fn server(ports: u16, secs: u64) -> std::io::Result<()> {
    giong::Builder::new().workers(1).build()?.run(move |_| async move {
        let served = Rc::new(Cell::new(0u64));
        for p in 0..ports {
            let listener = giong::net::TcpListener::bind(("127.0.0.1", 17000 + p)).expect("bind");
            let served = served.clone();
            giong::spawn(async move {
                loop {
                    let Ok(s) = listener.accept().await else {
                        continue;
                    };
                    let served = served.clone();
                    giong::spawn(async move {
                        let mut state = [0u64; 128];
                        loop {
                            let Ok(d) = s.recv().await else { return };
                            if d.is_empty() {
                                return;
                            }
                            let n = d.len();
                            drop(d);
                            state[0] += 1;
                            state[127] ^= state[0];
                            std::hint::black_box(&state);
                            served.set(served.get() + 1);
                            if s.write_all(vec![7u8; n]).await.0.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
        }
        while served.get() == 0 {
            giong::time::sleep(Duration::from_millis(50)).await;
        }
        // Warm-up: the client connects and staggers its start.
        giong::time::sleep(Duration::from_secs(2)).await;
        let (u0, s0) = rusage();
        let c0 = served.get();
        let t0 = Instant::now();
        giong::time::sleep(Duration::from_secs(secs)).await;
        let (u1, s1) = rusage();
        let c = (served.get() - c0) as f64;
        let el = t0.elapsed().as_secs_f64();
        println!(
            "{:.0},{:.0},{:.0}",
            c / el,
            (u1 - u0) * 1e9 / c,
            (s1 - s0) * 1e9 / c
        );
        std::process::exit(0);
    })
}

fn client(ports: u16, conns: usize) -> std::io::Result<()> {
    giong::Builder::new().workers(2).build()?.run(move |w| async move {
        let mut handles = Vec::new();
        for i in (w..conns).step_by(2) {
            handles.push(giong::spawn(async move {
                let port = 17000 + (i % ports as usize) as u16;
                let s = loop {
                    match giong::net::TcpStream::connect(("127.0.0.1", port)).await {
                        Ok(s) => break s,
                        Err(_) => giong::time::sleep(Duration::from_millis(10)).await,
                    }
                };
                let _ = s.set_nodelay(true);
                giong::time::sleep(Duration::from_millis(200 + (i % 97) as u64)).await;
                loop {
                    if s.write_all(vec![1u8; 32]).await.0.is_err() {
                        return;
                    }
                    match s.recv().await {
                        Ok(d) if !d.is_empty() => {}
                        _ => return,
                    }
                }
            }));
        }
        for h in handles {
            let _ = h.await;
        }
    })
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or("");
    match arg(1) {
        "tasks" => tasks(arg(2), arg(3).parse().expect("tasks")),
        "idle" => idle(arg(2), arg(3).parse().expect("tasks")),
        "server" => server(arg(2).parse().expect("ports"), arg(3).parse().expect("secs"))?,
        "client" => client(arg(2).parse().expect("ports"), arg(3).parse().expect("conns"))?,
        _ => eprintln!("usage: bench-prefetch tasks <giong|tokio> <n> | idle <giong|tokio> <n> | server <ports> <secs> | client <ports> <conns>"),
    }
    Ok(())
}
