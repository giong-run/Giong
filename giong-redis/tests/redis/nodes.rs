//! Starting extra `redis-server` processes for one test (cluster nodes,
//! sentinels): Linux only, as each dies with the test through
//! `PR_SET_PDEATHSIG`.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Kills a process the test started, and waits for it.
pub fn kill(pid: i32) {
    if pid > 0 {
        // SAFETY: plain system calls on a child process the test started.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
    }
}

/// A port for a server: below the ephemeral range, with `port + 10000`
/// (a cluster node's bus port) free too, both reserved for this test
/// binary (`server::reserve`).
pub fn free_port(taken: &[u16]) -> u16 {
    let low = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|r| r.split_whitespace().next()?.parse::<u16>().ok())
        .unwrap_or(32768);
    let to = low.saturating_sub(10_000).max(11_000);
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos()
        ^ std::process::id().wrapping_mul(2_654_435_761);
    loop {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let port = 10_000 + (seed % u32::from(to - 10_000)) as u16;
        if !taken.contains(&port) && crate::server::reserve(&[port, port + 10_000]) {
            return port;
        }
    }
}

/// Starts `bin` with `args`, its output in `log`; returns its pid.
pub fn spawn(bin: &Path, log: &Path, args: &[OsString]) -> i32 {
    let log = std::fs::File::create(log).unwrap();
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log));
    let (tx, rx) = std::sync::mpsc::channel();
    // The server dies with the thread that started it, which waits for it.
    std::thread::spawn(move || {
        use std::os::unix::process::CommandExt;
        // SAFETY: prctl is async-signal-safe and touches only this process.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("start redis-server");
        tx.send(child.id()).unwrap();
        let _ = child.wait();
    });
    rx.recv().unwrap() as i32
}

/// Checks that `client` is connected to the process `pid` the test started,
/// not to another test's server that took the port first.
pub async fn assert_ours(client: &giong_redis::Client, pid: i32) {
    let info: String = client
        .query(&giong_redis::cmd("INFO").arg("server"))
        .await
        .unwrap();
    let serving = info
        .lines()
        .find_map(|l| l.strip_prefix("process_id:"))
        .and_then(|p| p.trim().parse::<i32>().ok());
    assert_eq!(
        serving,
        Some(pid),
        "the port is served by another process than the one this test started"
    );
}

/// Polls `check` until it holds, for at most 30 s.
pub async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        giong::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Skips the test, with a message, when redis-server is not installed
/// (a failure with `GIONG_REDIS_REQUIRED=1`).
pub fn have_redis() -> bool {
    if crate::server::find_bin().is_some() {
        return true;
    }
    if std::env::var_os("GIONG_REDIS_REQUIRED").is_some_and(|v| v == "1") {
        panic!("GIONG_REDIS_REQUIRED=1 but redis-server was not found");
    }
    eprintln!("skipping: redis-server not found");
    false
}
