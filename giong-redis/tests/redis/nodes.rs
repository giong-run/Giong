//! Starting extra `redis-server` processes for one test (cluster nodes,
//! sentinels): Linux only, as each dies with the test through
//! `PR_SET_PDEATHSIG`.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError::Timeout};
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
fn free_port() -> u16 {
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
        if crate::server::reserve(&[port, port + 10_000]) {
            return port;
        }
    }
}

/// Times a server is started on a new port when its port was taken before it
/// could bind it.
const START_ATTEMPTS: usize = 5;

/// Starts `bin` on a free port with the arguments that `args` gives for it,
/// its output in `dir`/`port`.log; returns the port and the pid once the
/// server listens.
///
/// Test binaries that run at the same time do not know of each other's
/// ports, so another one may take the port first. The server ends then, and
/// is started on another port (#1240).
pub fn serve(bin: &Path, dir: &Path, args: impl Fn(u16) -> Vec<OsString>) -> (u16, i32) {
    for _ in 0..START_ATTEMPTS {
        let port = free_port();
        let log = dir.join(format!("{port}.log"));
        let (pid, ended) = spawn(bin, &log, &args(port));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            // First this, then the log: one that has ended says no more.
            let ended = ended.recv_timeout(Duration::from_millis(5)) != Err(Timeout);
            let said = std::fs::read(&log).unwrap_or_default();
            let said = String::from_utf8_lossy(&said);
            // Written once every port is bound, the second by a sentinel.
            if said.contains("Ready to accept connections") || said.contains("Sentinel ID is") {
                return (port, pid);
            }
            if ended && said.contains("Address already in use") {
                eprintln!("redis-server: port {port} was taken; trying another");
                break;
            }
            assert!(
                !ended && Instant::now() < deadline,
                "redis-server did not start: {said}"
            );
        }
    }
    panic!("redis-server found {START_ATTEMPTS} ports taken, one after the other");
}

/// Starts `bin` with `args`, its output in `log`; returns its pid, and what
/// hears when it has ended.
fn spawn(bin: &Path, log: &Path, args: &[OsString]) -> (i32, Receiver<()>) {
    let log = std::fs::File::create(log).unwrap();
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log));
    let (tx, rx) = std::sync::mpsc::channel();
    let (ended, has_ended) = std::sync::mpsc::channel();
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
        let _ = ended.send(());
    });
    (rx.recv().unwrap() as i32, has_ended)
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

#[test]
fn a_server_that_finds_its_port_taken_gets_another() {
    if !have_redis() {
        return;
    }
    let bin = crate::server::find_bin().unwrap();
    let dir = crate::server::new_dir("giong-rn");
    // Its own port, and the bus port of a cluster node.
    for (taken, cluster) in [(0, "no"), (10_000, "yes")] {
        let other = std::cell::RefCell::new(None);
        let (port, pid) = serve(&bin, &dir, |port| {
            other.borrow_mut().get_or_insert_with(|| {
                (
                    port,
                    std::net::TcpListener::bind(("127.0.0.1", port + taken)).unwrap(),
                )
            });
            let conf = dir.join(format!("nodes-{port}.conf"));
            let mut args: Vec<OsString> = vec!["--cluster-config-file".into(), conf.into()];
            for a in ["--port", &port.to_string(), "--bind", "127.0.0.1"] {
                args.push(a.into());
            }
            args.extend(["--cluster-enabled", cluster, "--save", ""].map(OsString::from));
            args.extend(["--dir".into(), dir.clone().into()]);
            args
        });
        assert_ne!(other.into_inner().unwrap().0, port);
        giong::block_on(async {
            let config = giong_redis::Config::new().host("127.0.0.1").port(port);
            let client = giong_redis::Client::connect(&config).await.unwrap();
            assert_ours(&client, pid).await;
        });
        kill(pid);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
