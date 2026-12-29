//! giong's own threads (blocking pools, a recording's writer, the accept
//! and signal threads) start on demand, mostly from a worker, and a thread
//! inherits the CPUs of the thread that starts it: with workers pinned they
//! must not stay on that worker's one CPU and take turns with it.

#![cfg(target_os = "linux")]

/// `Cpus_allowed_list` of a thread of this process, by its `status` file.
fn cpus(status: &str) -> String {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
        .unwrap()
        .trim()
        .to_string()
}

/// Name and CPUs of every thread of this process.
fn threads() -> Vec<(String, String)> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("status")).ok())
        .map(|s| {
            let name = s.lines().next().unwrap().trim_start_matches("Name:").trim();
            (name.to_string(), cpus(&s))
        })
        .collect()
}

#[test]
fn helper_threads_started_from_pinned_workers_run_on_every_cpu() {
    let process = cpus(&std::fs::read_to_string("/proc/thread-self/status").unwrap());
    if !process.contains(['-', ',']) {
        // One CPU: a pinned worker's CPU is every CPU there is.
        return;
    }
    let dir = std::env::temp_dir().join(format!("giong-helper-threads-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("f");
    std::fs::write(&file, b"x").unwrap();
    for driver in [giong::DriverKind::Epoll, giong::DriverKind::IoUring] {
        if driver == giong::DriverKind::IoUring && !io_uring_available() {
            continue;
        }
        let file = file.clone();
        let started = giong::Builder::new()
            .driver(driver)
            .workers(2)
            .pin_cores(true)
            .build();
        let Ok(rt) = started else { continue };
        rt.run(move |worker| {
            let file = file.clone();
            async move {
                // Pinned to one CPU each.
                let own = cpus(&std::fs::read_to_string("/proc/thread-self/status").unwrap());
                assert!(!own.contains(['-', ',']), "worker {worker} runs on {own}");
                let seen = giong::spawn_blocking(|| {
                    cpus(&std::fs::read_to_string("/proc/thread-self/status").unwrap())
                })
                .await
                .unwrap();
                assert_eq!(seen, process_cpus(), "spawn_blocking from worker {worker}");
                // A file operation on epoll goes to the blocking pool.
                assert_eq!(giong::fs::read(&file).await.unwrap(), b"x");
            }
        })
        .unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
    for (name, cpus) in threads() {
        // Workers (`giong-0`, `giong-1`) are pinned on purpose, and a joined
        // one can linger in /proc/self/task for a moment after its exit.
        let worker = name
            .strip_prefix("giong-")
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
        if name.starts_with("giong-") && !worker {
            assert_eq!(cpus, process, "thread {name}");
        }
    }
}

/// Peers that have closed their sending side, as clients that have asked for
/// all they want, and do not read: what is sent to them waits without a
/// thread of the kernel's for each, which would count among the threads the
/// process may have, and arrives whole once they read.
#[test]
fn sends_to_peers_that_have_closed_their_side_take_no_kernel_threads() {
    use giong::net::{TcpListener, TcpStream};
    use std::net::Shutdown;
    use std::time::Duration;

    const PEERS: usize = 12;
    const LEN: usize = 8 << 20;
    giong::block_on(async {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        for vectored in [false, true] {
            let (mut peers, mut sending) = (Vec::new(), Vec::new());
            for i in 0..PEERS {
                let to = TcpStream::connect(addr).await.unwrap();
                let peer = l.accept().await.unwrap();
                peer.shutdown(Shutdown::Write).unwrap();
                peers.push(peer);
                sending.push(giong::spawn(async move {
                    if vectored {
                        let half = vec![i as u8; LEN / 2];
                        to.write_all_vectored(vec![half.clone(), half]).await.0
                    } else {
                        to.write_all(vec![i as u8; LEN]).await.0
                    }
                }));
            }
            // Until the sockets hold all they take.
            giong::time::sleep(Duration::from_millis(200)).await;
            assert!(sending.iter().all(|s| !s.is_finished()), "none had to wait");
            // Not by the name for this thread's ring, `iou-wrk-<tid>`: in a
            // container that is not the thread id seen here. The rings of
            // other tests may have some of their own.
            let threads = threads();
            let kernels = threads.iter().filter(|(n, _)| n.starts_with("iou-wrk-"));
            let kernels = kernels.count();
            assert!(
                kernels < PEERS,
                "{kernels} for {PEERS} waiting sends, vectored: {vectored}"
            );

            for (i, peer) in peers.iter().enumerate() {
                let mut got = 0;
                while got < LEN {
                    let (n, buf) = peer.read(Vec::with_capacity(256 * 1024)).await;
                    assert_ne!(n.unwrap(), 0, "cut after {got} bytes");
                    assert!(buf.iter().all(|&b| b == i as u8));
                    got += buf.len();
                }
                assert_eq!(got, LEN);
            }
            for s in sending {
                s.await.unwrap().unwrap();
            }
        }
    });
}

/// The CPUs of the test's process, as its main thread has them.
fn process_cpus() -> String {
    let pid = std::process::id();
    cpus(&std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/status")).unwrap())
}

/// Whether io_uring works here (seccomp in docker, old kernels), unless the
/// job says it must.
fn io_uring_available() -> bool {
    let res = giong::Builder::new()
        .driver(giong::DriverKind::IoUring)
        .block_on(async {});
    if let Err(e) = &res {
        assert_ne!(
            std::env::var("GIONG_TEST_EXPECT_DRIVER").as_deref(),
            Ok("io_uring"),
            "io_uring must work here, but: {e}"
        );
    }
    res.is_ok()
}
