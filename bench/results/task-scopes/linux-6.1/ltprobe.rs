use io_uring::{opcode, squeue, types, IoUring};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

fn mono() -> (u64, u32) {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64, ts.tv_nsec as u32)
}

fn case(name: &str, abs: bool, skip: bool, nonblock: bool, defer: bool) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (mut s, _) = l.accept().unwrap();
    c.set_nonblocking(nonblock).unwrap();
    let mut ring = if defer {
        IoUring::builder().setup_single_issuer().setup_defer_taskrun().setup_taskrun_flag().setup_submit_all().build(8).unwrap()
    } else { IoUring::new(8).unwrap() };
    let mut buf = [0u8; 16];
    let ts = if abs {
        let (sec, nsec) = mono();
        let total = nsec as u64 + 100_000_000;
        types::Timespec::new().sec(sec + total / 1_000_000_000).nsec((total % 1_000_000_000) as u32)
    } else {
        types::Timespec::new().nsec(100_000_000)
    };
    let recv = opcode::Recv::new(types::Fd(c.as_raw_fd()), buf.as_mut_ptr(), 16).build().flags(squeue::Flags::IO_LINK).user_data(1);
    let mut lt = opcode::LinkTimeout::new(&ts);
    if abs { lt = lt.flags(types::TimeoutFlags::ABS); }
    let mut lt = lt.build().user_data(2);
    if skip { lt = lt.flags(squeue::Flags::SKIP_SUCCESS); }
    let t0 = Instant::now();
    unsafe { ring.submission().push(&recv).unwrap(); ring.submission().push(&lt).unwrap(); }
    ring.submit().unwrap();
    // Busy worker: data arrives at 300 ms, we look at 500 ms.
    std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(300)); s.write_all(b"late").unwrap(); std::thread::sleep(Duration::from_secs(2)); });
    std::thread::sleep(Duration::from_millis(500));
    ring.submit_and_wait(1).unwrap();
    let mut out = vec![];
    for cqe in ring.completion() { out.push((cqe.user_data(), cqe.result())); }
    println!("LTPROBE {name}: defer={defer} abs={abs} skip={skip} nonblock={nonblock} after {:?}: {:?}", t0.elapsed(), out);
}

fn main() {
    for defer in [false, true] {
        case("rel", false, false, true, defer);
        case("abs+skip", true, true, true, defer);
    }
}
