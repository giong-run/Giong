//! The hang guard (`Builder::hang_guard`): a worker held by a task that
//! blocks or computes without awaiting is reported, with the task, and a
//! worker that awaits, sleeps or spins for work is not.

use std::time::{Duration, Instant};

use giong::observe::Hang;

fn here(hang: &Hang, line: u32) -> bool {
    hang.task.is_some_and(|t| {
        // Windows writes the path with backslashes.
        t.file().replace('\\', "/").ends_with("tests/hang.rs") && t.line() == line
    })
}

/// Runs `block` in a task spawned on worker 0 of a two-worker runtime with
/// a hang guard of `after`, and returns the hangs reported, with the line
/// the task was spawned on.
fn run_blocking(after: Duration, block: fn()) -> (Vec<Hang>, u32) {
    let rt = giong::Builder::new()
        .workers(2)
        .hang_guard(after)
        .build()
        .unwrap();
    let handle = rt.handle();
    let line = line!() + 3;
    rt.run(move |w| async move {
        if w == 0 {
            giong::spawn(async move { block() }).await.unwrap();
        }
    })
    .unwrap();
    (handle.hangs(), line)
}

#[test]
fn a_blocking_call_is_reported_with_its_task_and_system_call() {
    let (hangs, line) = run_blocking(Duration::from_millis(50), || {
        std::thread::sleep(Duration::from_millis(400))
    });
    let mine: Vec<_> = hangs.iter().filter(|h| here(h, line)).collect();
    assert_eq!(mine.len(), 1, "one report for one stall: {hangs:#?}");
    let hang = mine[0];
    assert_eq!(hang.worker, 0);
    assert!(hang.ended, "{hang:?}");
    assert!(hang.blocked >= Duration::from_millis(200), "{hang:?}");
    assert!(hang.blocked < Duration::from_secs(30), "{hang:?}");
    #[cfg(target_os = "linux")]
    {
        let cpu = hang.cpu.expect("the worker's CPU time is read on Linux");
        assert!(cpu * 2 < hang.blocked, "a sleep uses no CPU: {hang:?}");
        let call = hang.syscall.as_deref().unwrap_or_default();
        // A sleep interrupted and resumed by the kernel reads as
        // restart_syscall: under the sandbox, io_uring's task work for a
        // probe ring the worker closed interrupts it a few ms in.
        assert!(
            call.contains("sleep") || call == "restart_syscall",
            "{hang:?}"
        );
    }
}

#[test]
fn a_loop_is_reported_as_computing() {
    let (hangs, line) = run_blocking(Duration::from_millis(50), || {
        // Not for a fixed time by the wall clock: a crowded machine once
        // gave this thread 68 ms of CPU time in 392 ms (#913). The loop
        // goes on until the guard has recorded the CPU time the test asks
        // for below, and more; a guard that never does fails the test
        // there, after 30 seconds.
        let handle = giong::handle();
        let start = Instant::now();
        let mut n = 0u64;
        loop {
            for _ in 0..50_000 {
                n = std::hint::black_box(n.wrapping_add(1));
            }
            let recorded = handle.hangs().iter().filter_map(|h| h.cpu).max();
            // The guard reads a thread's CPU time on Linux only.
            let enough = cfg!(any(not(target_os = "linux"), miri))
                || recorded >= Some(Duration::from_millis(150));
            let spun = start.elapsed();
            if (enough && spun >= Duration::from_millis(400)) || spun >= Duration::from_secs(30) {
                break;
            }
        }
    });
    let hang = hangs
        .iter()
        .find(|h| here(h, line))
        .unwrap_or_else(|| panic!("no report: {hangs:#?}"));
    assert!(hang.ended);
    assert!(hang.blocked >= Duration::from_millis(200), "{hang:?}");
    // The loop's own code makes no system call. Under ThreadSanitizer the
    // sanitizer's does: it maps new parts of the thread's trace (256 KiB
    // each), and the guard can read the thread in that mmap (#975).
    let sanitizer_call = cfg!(giong_tsan) && hang.syscall.as_deref().is_some_and(maps_memory);
    assert!(
        hang.syscall.is_none() || sanitizer_call,
        "the loop makes no system call: {hang:?}"
    );
    #[cfg(target_os = "linux")]
    {
        // A crowded machine may leave the thread off its CPU for most of
        // the loop: some CPU time, which the loop waited for, not all of it.
        let cpu = hang.cpu.expect("the worker's CPU time is read on Linux");
        assert!(cpu >= Duration::from_millis(100), "{hang:?}");
    }
}

/// Whether `call`, as [`Hang::syscall`] names it, maps or unmaps memory.
fn maps_memory(call: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        [
            libc::SYS_mmap,
            libc::SYS_munmap,
            libc::SYS_madvise,
            libc::SYS_mprotect,
        ]
        .iter()
        .any(|n| call == format!("syscall {n}"))
            || ["mmap", "munmap", "madvise", "mprotect"].contains(&call)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = call;
        false
    }
}

#[test]
fn without_the_guard_nothing_is_reported() {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    rt.run(|_| async { std::thread::sleep(Duration::from_millis(100)) })
        .unwrap();
    assert!(handle.hangs().is_empty());
}

#[test]
fn awaiting_sleeping_and_short_polls_are_not_hangs() {
    let rt = giong::Builder::new()
        .workers(2)
        .hang_guard(Duration::from_millis(500))
        .build()
        .unwrap();
    let handle = rt.handle();
    rt.run(|_| async {
        let start = Instant::now();
        // Short polls, many of them.
        while start.elapsed() < Duration::from_millis(600) {
            giong::yield_now().await;
        }
        // Asleep in the kernel.
        giong::time::sleep(Duration::from_millis(700)).await;
    })
    .unwrap();
    assert!(handle.hangs().is_empty(), "{:#?}", handle.hangs());
}

#[test]
fn spinning_for_work_is_not_a_hang() {
    let rt = giong::Builder::new()
        .workers(1)
        .spin_before_park(Duration::from_secs(5))
        .hang_guard(Duration::from_millis(50))
        .build()
        .unwrap();
    let handle = rt.handle();
    // The worker spins until the timer is due: 600 ms awake without a turn.
    rt.run(|_| giong::time::sleep(Duration::from_millis(600)))
        .unwrap();
    assert!(handle.hangs().is_empty(), "{:#?}", handle.hangs());
}

#[test]
fn block_on_names_its_main_future() {
    let mut handle = None;
    let line = line!() + 3;
    giong::Builder::new()
        .hang_guard(Duration::from_millis(50))
        .block_on(async {
            handle = Some(giong::handle());
            std::thread::sleep(Duration::from_millis(400));
        })
        .unwrap();
    let hangs = handle.unwrap().hangs();
    let hang = hangs
        .iter()
        .find(|h| here(h, line))
        .unwrap_or_else(|| panic!("no report: {hangs:#?}"));
    assert!(hang.ended, "{hang:?}");
}

#[test]
fn thresholds_are_bounded() {
    // Too short to tell a hang from a busy machine: raised to 10 ms, which
    // the 400 ms stall passes, and nothing short of it is reported.
    let (hangs, line) = run_blocking(Duration::from_nanos(1), || {
        std::thread::sleep(Duration::from_millis(400))
    });
    assert!(hangs.iter().any(|h| here(h, line)), "{hangs:#?}");
    // Zero is off.
    let (hangs, _) = run_blocking(Duration::ZERO, || {
        std::thread::sleep(Duration::from_millis(100))
    });
    assert!(hangs.is_empty());
}
