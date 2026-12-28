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
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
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
            let bin = bin()?;
            let socket = start(&bin);
            Some(url_at(&socket))
        })
        .as_ref()?;
    Some(base.replace("{db}", db))
}

/// The URL of the server at `socket`, for a database `{db}`.
fn url_at(socket: &Path) -> String {
    format!(
        "postgres:///{{db}}?host={}&port={PORT}&user=postgres",
        socket.display()
    )
}

/// Where the server's binaries are, or `None` after saying that there are
/// none.
fn bin() -> Option<PathBuf> {
    let bin = find_bin();
    if bin.is_none() {
        if std::env::var_os("GIONG_PG_REQUIRED").is_some_and(|v| v == "1") {
            panic!("GIONG_PG_REQUIRED=1 but no PostgreSQL binaries were found; set GIONG_PG_BIN");
        }
        eprintln!("skipping: no PostgreSQL server (set GIONG_DURABLE_PG or GIONG_PG_BIN)");
    }
    bin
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
    if let Some(server) = server {
        // An immediate shutdown. Killed, a server leaves its shared memory
        // behind until the machine starts again, and macOS has room for that
        // of 32.
        stop(server, libc::SIGQUIT);
    }
    if let Some(dir) = DIR.get() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Sends the server `signal`, and waits for its end.
fn stop((pid, ended): (u32, Receiver<()>), signal: i32) {
    // SAFETY: no memory is involved; the process was not waited for yet.
    unsafe { libc::kill(pid as i32, signal) };
    let _ = ended.recv_timeout(Duration::from_secs(20));
}

/// Starts the server and returns the directory of its socket.
fn start(bin: &Path) -> PathBuf {
    let (dir, socket) = new_dir();
    DIR.set(dir.clone()).unwrap();
    // SAFETY: registering a plain function to run at exit.
    unsafe { libc::atexit(stop_server) };
    initdb(bin, &dir);
    let server = serve(bin, &dir.join("data"), &socket);
    *SERVER.lock().unwrap() = Some(server);
    ready(bin, &socket);
    socket
}

/// A new directory for a server, and the one in it for its socket. Its name
/// is not made of the clock, which two tests that start at the same moment
/// can read alike (#1310).
fn new_dir() -> (PathBuf, PathBuf) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("giong-durable-pg-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => {
                let socket = dir.join("socket");
                std::fs::create_dir(&socket).unwrap();
                return (dir, socket);
            }
            // Left behind by an earlier process with the same id.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => panic!("cannot create {}: {e}", dir.display()),
        }
    }
}

/// Makes a cluster in `data` in `dir`.
fn initdb(bin: &Path, dir: &Path) {
    let owner = run_as();
    chown_tree(dir, owner);
    let out = command(bin.join("initdb"), owner)
        .arg("-D")
        .arg(dir.join("data"))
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
}

/// Runs a server on `data`: its process, and what hears that it ended.
fn serve(bin: &Path, data: &Path, socket: &Path) -> (u32, Receiver<()>) {
    // The server's durability does not matter here: the tests kill the
    // client, never the server.
    let mut cmd = command(bin.join("postgres"), run_as());
    cmd.arg("-D")
        .arg(data)
        .arg("-k")
        .arg(socket)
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
        .stderr(std::fs::File::create(socket.with_file_name("log")).unwrap());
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
    (starts.recv().expect("run postgres"), ended)
}

/// Waits until the server at `socket` answers.
fn ready(bin: &Path, socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let ready = Command::new(bin.join("pg_isready"))
            .arg("-q")
            .arg("-h")
            .arg(socket)
            .args(["-p", &PORT.to_string()])
            .status()
            .is_ok_and(|s| s.success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "PostgreSQL did not start:\n{}",
            std::fs::read_to_string(socket.with_file_name("log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A primary and a standby that knows only what the primary had when it was
/// [made](Self::copy). One of them runs, and the same URL leads to it.
pub struct Pair {
    bin: PathBuf,
    dir: PathBuf,
    running: Option<(u32, Receiver<()>)>,
}

impl Pair {
    /// The primary runs. `None`, after saying why, without a server to use.
    pub fn new() -> Option<Pair> {
        let bin = bin()?;
        let (dir, socket) = new_dir();
        let mut pair = Pair {
            bin,
            dir,
            running: None,
        };
        initdb(&pair.bin, &pair.dir);
        pair.running = Some(serve(&pair.bin, &pair.dir.join("data"), &socket));
        ready(&pair.bin, &socket);
        Some(pair)
    }

    pub fn url(&self, db: &str) -> String {
        url_at(&self.dir.join("socket")).replace("{db}", db)
    }

    /// Makes the standby of the primary as it is, which starts again.
    pub async fn copy(&mut self) {
        self.stop().await;
        let (primary, standby) = (self.dir.join("data"), self.dir.join("standby"));
        let copied = Command::new("cp")
            .arg("-a")
            .args([&primary, &standby])
            .status();
        assert!(copied.expect("run cp").success());
        // It waits for more of the primary's log, which nothing sends.
        std::fs::write(standby.join("standby.signal"), "").unwrap();
        self.lead_to("data").await;
    }

    /// Stops the one that runs, and starts the one in `data` (the primary) or
    /// `standby`.
    pub async fn lead_to(&mut self, which: &str) {
        self.stop().await;
        let socket = self.dir.join("socket");
        self.running = Some(serve(&self.bin, &self.dir.join(which), &socket));
        ready(&self.bin, &socket);
    }

    /// The other tasks go on meanwhile: a connection that one of them has just
    /// made keeps the server from its end until it says what it wants, for up
    /// to a minute.
    async fn stop(&mut self) {
        let Some((pid, ended)) = &self.running else {
            return;
        };
        // SAFETY: no memory is involved; the process was not waited for yet.
        unsafe { libc::kill(*pid as i32, libc::SIGINT) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while ended.try_recv() == Err(TryRecvError::Empty) {
            assert!(Instant::now() < deadline, "PostgreSQL did not stop");
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        self.running = None;
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        if let Some(server) = self.running.take() {
            stop(server, libc::SIGINT);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
