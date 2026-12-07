//! A listening socket shared by several workers (`TcpListener::from_std` on
//! duplicates of one socket, as systemd socket activation or a supervisor
//! hands it over): with `GIONG_SHARED_ACCEPT=poll`, a worker whose thread is
//! blocked keeps the others from no connection. The variable is read once
//! per process, so the test runs a copy of itself with it set.

#![cfg(target_os = "linux")]

use std::io::Read;
use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, Instant};

/// Two workers on duplicates of one socket. Worker 1 starts accepting
/// first, then blocks its thread; worker 0, free, must answer every new
/// connection at once.
#[test]
fn shared_child() {
    if std::env::var_os("GIONG_SHARED_ACCEPT_CHILD").is_none() {
        return;
    }
    let std_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = std_l.local_addr().unwrap();
    let copies = std::sync::Mutex::new(vec![
        Some(std_l.try_clone().unwrap()),
        Some(std_l.try_clone().unwrap()),
    ]);
    let copies = std::sync::Arc::new(copies);
    std::thread::spawn(move || {
        giong::Builder::new()
            .workers(2)
            .build()
            .unwrap()
            .run(move |worker| {
                let std_l = copies.lock().unwrap()[worker].take().unwrap();
                async move {
                    if worker == 0 {
                        giong::time::sleep(Duration::from_millis(300)).await;
                    }
                    let l = giong::net::TcpListener::from_std(std_l);
                    let accepting = giong::spawn(async move {
                        loop {
                            let s = l.accept().await.unwrap();
                            s.write_all(format!("worker {worker}\n").into_bytes())
                                .await
                                .0
                                .unwrap();
                        }
                    });
                    if worker == 1 {
                        // Long enough for the accept to be armed.
                        giong::time::sleep(Duration::from_millis(100)).await;
                        std::thread::sleep(Duration::from_secs(8));
                    }
                    drop(accepting.await);
                }
            })
            .unwrap();
    });
    // Worker 0 accepts by now, worker 1 is blocked.
    std::thread::sleep(Duration::from_millis(900));
    let started = Instant::now();
    for i in 0..10 {
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut line = String::new();
        c.read_to_string(&mut line).unwrap_or_else(|e| {
            panic!(
                "connection {i}, {:?} after the first: {e}",
                started.elapsed()
            )
        });
        assert_eq!(line, "worker 0\n", "connection {i}");
    }
    // The blocked worker never returns in time: end the process here.
    std::process::exit(0);
}

#[test]
fn a_blocked_worker_keeps_a_shared_listener_from_nobody() {
    if std::env::var_os("GIONG_SHARED_ACCEPT_CHILD").is_some() {
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "shared_child", "--nocapture", "--test-threads=1"])
        .env("GIONG_SHARED_ACCEPT_CHILD", "1")
        .env("GIONG_SHARED_ACCEPT", "poll")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
