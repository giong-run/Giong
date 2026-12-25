//! The PostgreSQL server the tests use.
//!
//! `GIONG_DURABLE_PG` names one as a URL (bench/durable/pg.sh starts one at
//! postgres://postgres@127.0.0.1:5433/postgres). Without it the tests start a
//! throwaway server once per test binary: a fresh cluster in a temporary
//! directory, listening on a Unix socket only (so no TCP port can be taken
//! from under it), stopped when the binary exits. Its binaries are found
//! through `GIONG_PG_BIN`, then in `/usr/lib/postgresql/<version>/bin`
//! (Debian, Ubuntu and the GitHub runners), then on `PATH`. Without them the
//! tests are skipped with a message, unless `GIONG_PG_REQUIRED=1` (CI sets
//! it), which makes that a failure.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The socket's port: any number names the socket file, and the directory
/// is this binary's own.
const PORT: u16 = 5432;

static BASE: OnceLock<Option<String>> = OnceLock::new();
/// The server's process, and what hears that it ended.
static SERVER: Mutex<Option<(u32, Receiver<()>)>> = Mutex::new(None);
static DIR: OnceLock<PathBuf> = OnceLock::new();

/// A URL for the database `db` on the server, or `None` (after saying why)
/// when there is no server to use.
pub fn url(db: &str) -> Option<String> {
    let base = BASE
        .get_or_init(|| {
            if let Ok(url) = std::env::var("GIONG_DURABLE_PG") {
                let base = url.rsplit_once('/').expect("a URL with a database").0;
                return Some(format!("{base}/{{db}}"));
            }
            let Some(bin) = find_bin() else {
                if std::env::var_os("GIONG_PG_REQUIRED").is_some_and(|v| v == "1") {
                    panic!("GIONG_PG_REQUIRED=1 but no PostgreSQL binaries were found; set GIONG_PG_BIN");
                }
                eprintln!("skipping: no PostgreSQL server (set GIONG_DURABLE_PG or GIONG_PG_BIN)");
                return None;
            };
            let socket = start(&bin);
            Some(format!(
                "postgres:///{{db}}?host={}&port={PORT}&user=postgres",
                socket.display()
            ))
        })
        .as_ref()?;
    Some(base.replace("{db}", db))
}

fn find_bin() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("GIONG_PG_BIN") {
        return Some(PathBuf::from(dir));
    }
    let mut versions: Vec<(u32, PathBuf)> = std::fs::read_dir("/usr/lib/postgresql")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let v = e.file_name().to_str()?.parse().ok()?;
            let bin = e.path().join("bin");
            bin.join("initdb").exists().then_some((v, bin))
        })
        .collect();
    versions.sort();
    if let Some((_, bin)) = versions.pop() {
        return Some(bin);
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .find(|dir| dir.join("initdb").exists() && dir.join("postgres").exists())
    })
}

/// PostgreSQL refuses to run as root: when the tests do, the server runs as
/// the `postgres` user.
fn run_as() -> Option<(u32, u32)> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return None;
    }
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        (f.first() == Some(&"postgres")).then(|| (f[2].parse().unwrap(), f[3].parse().unwrap()))
    })
}

fn command(path: PathBuf, owner: Option<(u32, u32)>) -> Command {
    let mut cmd = Command::new(path);
    if let Some((uid, gid)) = owner {
        cmd.uid(uid).gid(gid);
    }
    cmd
}

fn chown_tree(path: &Path, owner: Option<(u32, u32)>) {
    let Some((uid, gid)) = owner else { return };
    std::os::unix::fs::chown(path, Some(uid), Some(gid)).unwrap();
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            chown_tree(&entry.unwrap().path(), owner);
        }
    }
}

extern "C" fn stop_server() {
    let server = SERVER.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some((pid, ended)) = server {
        // An immediate shutdown. Killed, a server leaves its shared memory
        // behind until the machine starts again, and macOS has room for that
        // of 32.
        // SAFETY: no memory is involved; the process was not waited for yet.
        unsafe { libc::kill(pid as i32, libc::SIGQUIT) };
        let _ = ended.recv_timeout(Duration::from_secs(20));
    }
    if let Some(dir) = DIR.get() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Starts the server and returns the directory of its socket.
fn start(bin: &Path) -> PathBuf {
    let owner = run_as();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("giong-durable-pg-{}-{stamp}", std::process::id()));
    let (data, socket) = (dir.join("data"), dir.join("socket"));
    std::fs::create_dir_all(&socket).unwrap();
    DIR.set(dir.clone()).unwrap();
    // SAFETY: registering a plain function to run at exit.
    unsafe { libc::atexit(stop_server) };
    chown_tree(&dir, owner);

    let out = command(bin.join("initdb"), owner)
        .arg("-D")
        .arg(&data)
        .args([
            "-U",
            "postgres",
            "-A",
            "trust",
            "-E",
            "UTF8",
            "--locale=C",
            "--no-sync",
        ])
        .output()
        .expect("run initdb");
    assert!(
        out.status.success(),
        "initdb failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The server's durability does not matter here: the tests kill the
    // client, never the server.
    let log = dir.join("log");
    let mut cmd = command(bin.join("postgres"), owner);
    cmd.arg("-D")
        .arg(&data)
        .arg("-k")
        .arg(&socket)
        .args(["-p", &PORT.to_string()])
        .args(["-c", "listen_addresses=", "-c", "fsync=off"])
        .args(["-c", "synchronous_commit=off", "-c", "full_page_writes=off"])
        .args([
            "-c",
            "max_connections=200",
            "-c",
            "log_min_messages=warning",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap());
    // Linux tells the server when the thread that started it ends: when this
    // process is killed.
    #[cfg(target_os = "linux")]
    // SAFETY: prctl is async-signal-safe and touches only the new process.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGQUIT);
            Ok(())
        });
    }
    let (started, starts) = channel();
    let (ends, ended) = channel();
    std::thread::spawn(move || {
        let mut child = cmd.spawn().expect("run postgres");
        started.send(child.id()).unwrap();
        let _ = child.wait();
        let _ = ends.send(());
    });
    let pid = starts.recv().expect("run postgres");
    *SERVER.lock().unwrap() = Some((pid, ended));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let ready = Command::new(bin.join("pg_isready"))
            .arg("-q")
            .arg("-h")
            .arg(&socket)
            .args(["-p", &PORT.to_string()])
            .status()
            .is_ok_and(|s| s.success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "PostgreSQL did not start:\n{}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    socket
}
