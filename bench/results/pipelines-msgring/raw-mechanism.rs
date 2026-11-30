//! Cross-thread wake ping-pong between two io_uring threads, set up like
//! giong's workers (SINGLE_ISSUER | DEFER_TASKRUN | TASKRUN_FLAG).
//! eventfd: write(2) to the peer's eventfd, which has a Read armed on its ring.
//! msgring2: MSG_RING SQE submitted at once (io_uring_enter), then wait.
//! msgring1: MSG_RING SQE submitted together with the wait (one enter).
use io_uring::{opcode, squeue::Flags, types, IoUring};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Barrier};
use std::time::Instant;

fn ring() -> IoUring {
    IoUring::builder()
        .setup_single_issuer()
        .setup_defer_taskrun()
        .setup_taskrun_flag()
        .setup_submit_all()
        .build(256)
        .unwrap()
}

fn pin(cpu: usize) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set);
    }
}

fn cpu_us() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) };
    let t = |tv: libc::timeval| tv.tv_sec as f64 * 1e6 + tv.tv_usec as f64;
    t(ru.ru_utime) + t(ru.ru_stime)
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or("eventfd".into());
    let n: u64 = std::env::args().nth(2).map_or(200_000, |s| s.parse().unwrap());
    let efds: Vec<i32> = (0..2).map(|_| unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) }).collect();
    let ring_fds = Arc::new(std::sync::Mutex::new(vec![-1i32; 2]));
    let barrier = Arc::new(Barrier::new(2));
    let threads: Vec<_> = (0..2usize)
        .map(|me| {
            let (mode, efds, ring_fds, barrier) = (mode.clone(), efds.clone(), ring_fds.clone(), barrier.clone());
            std::thread::spawn(move || {
                pin(me);
                let mut r = ring();
                ring_fds.lock().unwrap()[me] = r.as_raw_fd();
                barrier.wait();
                let peer_ring = ring_fds.lock().unwrap()[1 - me];
                let mut buf = 0u64;
                let arm = |r: &mut IoUring, buf: &mut u64| {
                    let sqe = opcode::Read::new(types::Fd(efds[me]), buf as *mut u64 as *mut u8, 8).build().user_data(1);
                    unsafe { r.submission().push(&sqe).unwrap() };
                };
                if mode == "eventfd" {
                    arm(&mut r, &mut buf);
                    r.submit().unwrap();
                }
                barrier.wait();
                let (t0, c0) = (Instant::now(), cpu_us());
                let wake = |r: &mut IoUring| match mode.as_str() {
                    "eventfd" => {
                        let one = 1u64;
                        unsafe { libc::write(efds[1 - me], &one as *const u64 as *const _, 8) };
                    }
                    _ => {
                        let sqe = opcode::MsgRingData::new(types::Fd(peer_ring), 0, 7, None)
                            .build()
                            .flags(Flags::SKIP_SUCCESS)
                            .user_data(2);
                        unsafe { r.submission().push(&sqe).unwrap() };
                        if mode == "msgring2" {
                            r.submit().unwrap();
                        }
                    }
                };
                let wait = |r: &mut IoUring, buf: &mut u64| {
                    loop {
                        r.submit_and_wait(1).unwrap();
                        let mut got = false;
                        let mut rearm = false;
                        for cqe in r.completion() {
                            assert!(cqe.result() >= 0, "cqe {}", cqe.result());
                            if cqe.user_data() == 1 { rearm = true; }
                            got = true;
                        }
                        if rearm { arm(r, buf); }
                        if got { return; }
                    }
                };
                for _ in 0..n {
                    if me == 0 {
                        wake(&mut r);
                        wait(&mut r, &mut buf);
                    } else {
                        wait(&mut r, &mut buf);
                        wake(&mut r);
                    }
                }
                let out = (t0.elapsed().as_secs_f64(), cpu_us() - c0);
                r.submit().unwrap();
                out
            })
        })
        .collect();
    let res: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let wall = res[0].0;
    let cpu: f64 = res.iter().map(|r| r.1).sum();
    println!(
        "{mode} n={n} round_trip_us={:.2} cpu_us_per_round_trip={:.2}",
        wall * 1e6 / n as f64,
        cpu / n as f64
    );
}
