// How often does a listener that was closed still hold its port, `after` ms on,
// because a program started by another thread has a copy of it?
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};
static STARTS: std::sync::RwLock<()> = std::sync::RwLock::new(());
static STOP: AtomicBool = AtomicBool::new(false);
static SPAWNS: AtomicU32 = AtomicU32::new(0);
fn main() {
    let threads: usize = std::env::args().nth(1).unwrap().parse().unwrap();
    let secs: u64 = std::env::args().nth(2).unwrap().parse().unwrap();
    let spawners: Vec<_> = (0..threads).map(|_| std::thread::spawn(|| {
        while !STOP.load(Relaxed) {
            // As a service does, it stays for a while.
            let mut c = { let _others = STARTS.read().unwrap(); Command::new("sleep").arg("0.4").stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap() };
            SPAWNS.fetch_add(1, Relaxed);
            std::thread::spawn(move || c.wait());
            std::thread::sleep(Duration::from_millis(20));
        }
    })).collect();
    let start = Instant::now();
    let (mut rounds, mut at_once, mut later) = (0u32, 0u32, 0u32);
    let mut port = 20000u16;
    let mut pending: Vec<(Instant, u16)> = Vec::new();
    let mut held_ms = Vec::new();
    while start.elapsed() < Duration::from_secs(secs) {
        port = if port >= 32000 { 20000 } else { port + 1 };
        { let _alone = STARTS.write().unwrap(); let Ok(l) = TcpListener::bind(("127.0.0.1", port)) else { continue }; drop(l); }
        rounds += 1;
        if { let _alone = STARTS.write().unwrap(); TcpListener::bind(("127.0.0.1", port)).is_err() } {
            at_once += 1;
            pending.push((Instant::now(), port));
        }
        pending.retain(|(at, p)| {
            if { let _alone = STARTS.write().unwrap(); TcpListener::bind(("127.0.0.1", *p)).is_ok() } { held_ms.push(at.elapsed().as_millis() as u32); false } else { true }
        });
        std::thread::sleep(Duration::from_micros(200));
    }
    later += held_ms.iter().filter(|ms| **ms >= 50).count() as u32;
    held_ms.sort_unstable();
    println!("{threads} threads: {rounds} closed, {} programs started, refused at once {at_once}, still after 50 ms {later}, longest {:?} ms", SPAWNS.load(Relaxed), held_ms.last());
    STOP.store(true, Relaxed);
    for s in spawners { s.join().unwrap(); }
}
