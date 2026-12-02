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
