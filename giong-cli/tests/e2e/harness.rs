//! Running the real `giong` binary the way a person or an agent does: in a
//! directory of its own, with a controlled environment, a timeout, and the
//! output checked against the contract in `src/report.rs`.
//!
//! Standard library only (and giong_json, which the crate already uses), so
//! the tests build wherever the command builds: Linux, macOS and Windows.

use std::ffi::OsString;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use giong_json::Value;

/// The binary under test, built by cargo for this test target.
pub const GIONG: &str = env!("CARGO_BIN_EXE_giong");

/// The version every JSON document must carry.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Cargo sets these for the test binary (and a sanitizer job sets RUSTFLAGS
/// and TSAN_OPTIONS for it, with a file of this repository that a giong in the
/// build sandbox could not read; CI and the burn-in set RUST_BACKTRACE); a
/// person's shell does not, so giong runs without them. Tests that want them
/// set them again.
pub const NOT_IN_A_SHELL: [&str; 7] = [
    "CARGO",
    "RUSTC",
    "RUSTC_WRAPPER",
    "CARGO_TARGET_DIR",
    "RUSTFLAGS",
    "RUST_BACKTRACE",
    "TSAN_OPTIONS",
];

/// Has `cmd` start without them: for a giong or a cargo that a test starts by
/// itself.
pub fn as_from_a_shell(cmd: &mut Command) -> &mut Command {
    for k in NOT_IN_A_SHELL {
        cmd.env_remove(k);
    }
    cmd
}

/// How long a command may run before the test calls it hung. Commands that
/// are expected to be quick (everything but a build) must finish well inside.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// A directory removed when the value is dropped (kept when
/// `GIONG_E2E_KEEP=1`, to look at after a failure).
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("giong-e2e-{}-{}-{tag}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create a temporary directory");
        // Canonical, so paths the command prints compare equal (macOS's
        // /var -> /private/var, Windows' short names).
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        // Windows' canonical form is the verbatim `\\?\C:\...`, which no
        // command prints; keep the plain drive form.
        #[cfg(windows)]
        let path = match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
            Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
            _ => path,
        };
        TempDir { path }
    }

    /// A directory `rel` in this one, as a project below the files of others.
    pub fn inside(&self, rel: &str) -> TempDir {
        let path = self.path.join(rel);
        std::fs::create_dir_all(&path).expect("create a directory");
        TempDir { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, p: impl AsRef<Path>) -> PathBuf {
        self.path.join(p)
    }

    /// Writes a file, making its directories.
    pub fn write(&self, rel: &str, text: &str) -> PathBuf {
        let p = self.path.join(rel);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(&p, text).unwrap();
        p
    }

    pub fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    /// Writes a script that is to be run, making its directories.
    #[cfg(unix)]
    pub fn program(&self, rel: &str, text: &str) -> PathBuf {
        let p = self.path.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        write_program(&p, text);
        p
    }
}

/// Writes a script that is to be run ([`copy_program`]).
#[cfg(unix)]
pub fn write_program(p: &Path, text: &str) {
    let name = p.file_name().unwrap().to_str().unwrap();
    let source = p.with_file_name(format!(".{name}.txt"));
    std::fs::write(&source, text).unwrap();
    copy_program(&source, p);
    std::fs::remove_file(source).unwrap();
}

/// Makes the program `to` of the file `from`. `cp` writes it, never this
/// process: a child that another test's thread forks while a file is open for
/// writing here keeps it open until its own exec, and running the file then
/// fails with ETXTBSY ("Text file busy").
#[cfg(unix)]
pub fn copy_program(from: &Path, to: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let cp = Command::new("cp").arg(from).arg(to).status().expect("cp");
    assert!(cp.success(), "cp {} {}", from.display(), to.display());
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if std::env::var_os("GIONG_E2E_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&self.path);
        } else {
            eprintln!("kept {}", self.path.display());
        }
    }
}

/// The process that `giong dev` serves with. Its number alone does not tell it
/// from one before it: a system gives the number of a process that has ended to
/// a new one. Windows did so in 11 of 5,553 restarts, five seconds later.
#[derive(Clone, Debug)]
pub struct Service {
    pub pid: u64,
    started: String,
    restarts: u64,
}

impl PartialEq for Service {
    fn eq(&self, other: &Service) -> bool {
        // On Windows giong notes the program's name in place of the time.
        let same_start =
            self.started == other.started && (!cfg!(windows) || self.restarts == other.restarts);
        self.pid == other.pid && same_start
    }
}

impl Service {
    /// The one that the runner of the project at `root` names now.
    pub fn of(root: &Path) -> Service {
        let since = Instant::now();
        loop {
            // Windows may refuse a file at the moment it is replaced.
            let text = std::fs::read_to_string(root.join(".giong/dev.json")).unwrap_or_default();
            let state = giong_json::parse(&text).unwrap_or(Value::Null);
            if let Some(service) = Service::in_state(&state) {
                return service;
            }
            assert!(since.elapsed() < Duration::from_secs(10), "{state:#}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The one in `state`, the content of a `dev.json`, if any serves.
    pub fn in_state(state: &Value) -> Option<Service> {
        Some(Service {
            pid: state["service_pid"].as_u64()?,
            started: state["service_started"].as_str()?.to_string(),
            restarts: state["restarts"].as_u64()?,
        })
    }
}

/// A `giong` invocation being set up.
pub struct Run {
    args: Vec<OsString>,
    dir: Option<PathBuf>,
    env: Vec<(OsString, Option<OsString>)>,
    timeout: Duration,
    stdin: Option<Vec<u8>>,
    program: PathBuf,
}

/// Starts setting up `giong <args>`.
pub fn giong<I, S>(args: I) -> Run
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    Run {
        args: args.into_iter().map(Into::into).collect(),
        dir: None,
        env: Vec::new(),
        timeout: DEFAULT_TIMEOUT,
        stdin: None,
        program: GIONG.into(),
    }
}

impl Run {
    /// Another copy of the command in place of the one under test.
    pub fn program(mut self, p: impl Into<PathBuf>) -> Run {
        self.program = p.into();
        self
    }

    pub fn arg(mut self, a: impl Into<OsString>) -> Run {
        self.args.push(a.into());
        self
    }

    pub fn dir(mut self, d: impl AsRef<Path>) -> Run {
        self.dir = Some(d.as_ref().to_path_buf());
        self
    }

    pub fn env(mut self, k: impl Into<OsString>, v: impl Into<OsString>) -> Run {
        self.env.push((k.into(), Some(v.into())));
        self
    }

    pub fn env_remove(mut self, k: impl Into<OsString>) -> Run {
        self.env.push((k.into(), None));
        self
    }

    pub fn timeout(mut self, t: Duration) -> Run {
        self.timeout = t;
        self
    }

    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Run {
        self.stdin = Some(bytes.into());
        self
    }

    /// Runs it to the end (or the timeout) and gives what it printed.
    pub fn run(self) -> Out {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args);
        as_from_a_shell(&mut cmd);
        cmd.env("NO_COLOR", "1");
        for (k, v) in &self.env {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
        if let Some(d) = &self.dir {
            cmd.current_dir(d);
        }
        run_with_timeout(cmd, self.stdin, self.timeout, &self.args)
    }
}

/// What a run printed and how it ended.
#[derive(Debug)]
pub struct Out {
    pub args: Vec<OsString>,
    /// `None` when it was killed at the timeout.
    pub status: Option<ExitStatus>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
}

impl Out {
    /// The exit code; panics with the output when the command hung or was
    /// killed by a signal.
    pub fn code(&self) -> i32 {
        match self.status {
            None => panic!(
                "giong {} did not finish in time (killed after {:?})\n{}",
                self.cmdline(),
                self.elapsed,
                self.dump()
            ),
            Some(s) => s
                .code()
                .unwrap_or_else(|| panic!("giong {} died: {s:?}\n{}", self.cmdline(), self.dump())),
        }
    }

    pub fn cmdline(&self) -> String {
        self.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn dump(&self) -> String {
        format!(
            "--- stdout ---\n{}\n--- stderr ---\n{}",
            self.stdout, self.stderr
        )
    }

    /// Asserts the exit code.
    pub fn expect_code(&self, want: i32) -> &Out {
        let got = self.code();
        assert_eq!(
            got,
            want,
            "giong {}: exit code {got}, want {want}\n{}",
            self.cmdline(),
            self.dump()
        );
        self
    }

    /// The single JSON document on stdout, checked against the report
    /// contract for `command`, and the exit code checked against it.
    pub fn report(&self, command: &str) -> Value {
        let code = self.code();
        let v = crate::schema::parse_single_document(&self.stdout)
            .unwrap_or_else(|e| panic!("giong {}: {e}\n{}", self.cmdline(), self.dump()));
        if let Err(e) = crate::schema::check_report(&v, command) {
            panic!(
                "giong {}: the JSON does not follow the contract: {e}\n{}",
                self.cmdline(),
                self.dump()
            );
        }
        let want = crate::schema::exit_code_for(&v);
        assert_eq!(
            code,
            want,
            "giong {}: exit code {code} does not match the document (want {want})\n{}",
            self.cmdline(),
            self.dump()
        );
        v
    }
}

/// A program that one test starts gets a copy of the sockets that another one
/// has open: until its exec, and on macOS, where std cannot make a socket and
/// mark it close-on-exec in one step, now and then for as long as it runs. The
/// port of a listener that was closed is not free then. So none is started
/// while a listener is made ([`listen_at`]), nor while one comes and goes
/// ([`free_ports`], [`is_free`]).
static STARTS: RwLock<()> = RwLock::new(());

/// Starts `cmd`, a giong or another program that goes on for a while.
pub fn start_program(cmd: &mut Command) -> Child {
    let _others_too = STARTS.read().unwrap_or_else(|e| e.into_inner());
    cmd.spawn()
        .unwrap_or_else(|e| panic!("cannot start {cmd:?}: {e}"))
}

/// A listener at `port` of 127.0.0.1, if nobody else has it.
pub fn listen_at(port: u16) -> std::io::Result<TcpListener> {
    let _alone = STARTS.write().unwrap_or_else(|e| e.into_inner());
    TcpListener::bind(("127.0.0.1", port))
}

/// Whether nobody has `port` of 127.0.0.1.
pub fn is_free(port: u16) -> bool {
    let _alone = STARTS.write().unwrap_or_else(|e| e.into_inner());
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

fn run_with_timeout(
    mut cmd: Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
    args: &[OsString],
) -> Out {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let start = Instant::now();
    let mut child = start_program(&mut cmd);
    if let Some(bytes) = stdin {
        let mut w = child.stdin.take().unwrap();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = w.write_all(&bytes);
        });
    }
    // Each reader keeps what it has read so far where `join` can take it
    // without waiting for the end of the stream: the pipe can stay open after
    // giong exits when another process holds a copy of its write end. A child
    // that a parallel test starts at the same moment can inherit one where
    // std cannot create a pipe and mark it close-on-exec in one step (macOS
    // has no pipe2), and keeps it for as long as it runs.
    let reader = |mut r: Box<dyn Read + Send>| {
        let got = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&got);
        let t = std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match r.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => shared.lock().unwrap().extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        (t, got)
    };
    let out_t = reader(Box::new(child.stdout.take().unwrap()));
    let err_t = reader(Box::new(child.stderr.take().unwrap()));
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("waiting for giong: {e}"),
        }
    };
    let elapsed = start.elapsed();
    // After a kill, a grandchild (a fake tool that sleeps) may still hold the
    // pipes, and so may another test's child (see `reader`): do not wait for
    // it forever. giong itself has exited by now, so everything it wrote is
    // already in the pipe, and the reader takes it within the grace period.
    let killed = status.is_none();
    let deadline = Instant::now() + Duration::from_secs(5);
    let join = |(t, got): (std::thread::JoinHandle<()>, Arc<Mutex<Vec<u8>>>)| -> String {
        while !t.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let open = !t.is_finished();
        let mut text = String::from_utf8_lossy(&got.lock().unwrap()).into_owned();
        if open && killed {
            text.push_str("<output still open after the kill>");
        }
        text
    };
    Out {
        args: args.to_vec(),
        status,
        stdout: join(out_t),
        stderr: join(err_t),
        elapsed,
    }
}

/// A fake program (`rustc`, `cargo`, `cc`...) in `dir`, written as a shell
/// script on Unix and a batch file on Windows. `unix` and `windows` are the
/// bodies. Returns the path to give in `RUSTC`/`CARGO`, or the directory to
/// put first on `PATH`.
pub fn fake_tool(dir: &Path, name: &str, unix: &str, windows: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    #[cfg(windows)]
    let p = {
        let _ = unix;
        let p = dir.join(format!("{name}.cmd"));
        std::fs::write(&p, format!("@echo off\r\n{windows}\r\n")).unwrap();
        p
    };
    #[cfg(unix)]
    let p = {
        let _ = windows;
        let p = dir.join(name);
        write_program(&p, &format!("#!/bin/sh\n{unix}\n"));
        p
    };
    p
}

/// `PATH` with `dir` first.
pub fn path_with(dir: &Path) -> OsString {
    let mut paths = vec![dir.to_path_buf()];
    if let Some(p) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&p));
    }
    std::env::join_paths(paths).unwrap()
}

/// A package with no dependencies to fetch, so the tests run offline.
pub fn new_package(dir: &TempDir, name: &str, extra_manifest: &str) -> PathBuf {
    dir.write(
        "Cargo.toml",
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [workspace]\n{extra_manifest}"
        ),
    );
    dir.write("src/main.rs", "fn main() {\n    println!(\"hello\");\n}\n");
    dir.path().to_path_buf()
}

/// The commands this build of `giong` has, from `giong help --json`.
pub fn commands() -> Vec<String> {
    let out = giong(["help", "--json"]).run();
    let v = out.report("help");
    v["data"]["commands"]
        .as_array()
        .expect("help --json lists data.commands")
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect()
}

/// Whether this build has `name`; prints a note when it does not, so a
/// scenario for a command still being written shows as skipped in the log.
pub fn has_command(name: &str) -> bool {
    let has = commands().iter().any(|c| c == name);
    if !has {
        eprintln!("SKIP: this giong has no `{name}` command yet");
    }
    has
}

/// Slow tests (real builds of generated projects) run when `GIONG_E2E_SLOW=1`
/// (the cli-e2e workflow sets it).
pub fn slow_enabled(test: &str) -> bool {
    let on = std::env::var_os("GIONG_E2E_SLOW").is_some_and(|v| v != "0");
    if !on {
        eprintln!("SKIP: {test} is slow; run with GIONG_E2E_SLOW=1");
    }
    on
}

/// A TCP port on 127.0.0.1 for a test to hand to something that binds it
/// later (a service, a fake database, a dashboard). No other call in this
/// test binary gets the same port, and it lies below the range the system
/// picks from for port 0 and for the source port of outgoing connections
/// (Linux's `ip_local_port_range`, 32768 and up by default; 49152 and up on
/// macOS and Windows). A port that `bind("127.0.0.1:0")` returned and closed
/// came from that range, so a parallel test's bind or connect could take it
/// before its user bound it, and two such calls in a row could return the
/// same number (issue #949). Each port here was free when checked; a port
/// some other program holds is skipped.
pub fn free_port() -> u16 {
    free_ports(1)
}

/// The first of `count` ports in a row, each as [`free_port`] gives one: for
/// a test in which a program looks for the next free one by itself.
pub fn free_ports(count: u16) -> u16 {
    let _alone = STARTS.write().unwrap_or_else(|e| e.into_inner());
    in_a_row(count).1
}

/// As [`free_ports`], for a test that takes the first one itself: with the
/// listener that found it free. Closed and bound again it is refused now and
/// then: a program that another test starts at that moment has a copy of the
/// listener until its exec, and with it the port (issue #1260; on Linux 35
/// in 10,000 times beside three threads that start programs).
pub fn held_ports(count: u16) -> (TcpListener, u16) {
    let _alone = STARTS.write().unwrap_or_else(|e| e.into_inner());
    in_a_row(count)
}

fn in_a_row(count: u16) -> (TcpListener, u16) {
    use std::sync::atomic::AtomicU32;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let (low, high) = fixed_ports();
    assert!(
        low < high,
        "the system hands out ports from {high} up (ip_local_port_range), which \
         leaves the e2e tests no ports of their own from {low}: raise its low \
         end above {low}, or lower the start in fixed_ports()"
    );
    let span = u32::from(high - low);
    // Test binaries running at the same time start at different places.
    let start = std::process::id().wrapping_mul(7919) % span;
    loop {
        let n = NEXT.fetch_add(count.into(), Ordering::Relaxed);
        assert!(n < span, "every port in {low}..{high} was tried");
        let first = low + ((start + n) % span) as u16;
        let end = first.saturating_add(count);
        let bind = |port| TcpListener::bind(("127.0.0.1", port));
        if end > high {
            continue;
        }
        let Ok(held) = bind(first) else { continue };
        if (first + 1..end).all(|port| bind(port).is_ok()) {
            return (held, first);
        }
    }
}

/// The ports `free_port` hands out: 20000 up to the start of the system's
/// own range, at most 32768.
fn fixed_ports() -> (u16, u16) {
    let ephemeral_low = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<u16>().ok())
        .unwrap_or(32768);
    (20000, ephemeral_low.min(32768))
}

/// Finds files under `dir` whose text contains `needle`.
pub fn grep_files(dir: &Path, ext: &str, needle: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name();
            if name == "target" || name == ".git" {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == ext)
                && std::fs::read_to_string(&p).is_ok_and(|t| t.contains(needle))
            {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Whether cargo and rustc run here. CI also runs this binary in a bare
/// container (ci.yml's docker job: no cargo, rustc or git), where the tests
/// that build a project skip with a note.
pub fn toolchain(test: &str) -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let has = *HAS.get_or_init(|| {
        ["cargo", "rustc"].iter().all(|t| {
            Command::new(t)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
    });
    if !has {
        eprintln!("SKIP: {test} needs cargo and rustc, which are not on PATH");
    }
    has
}

/// Whether rustfmt is here; a note when it is not.
pub fn has_rustfmt(test: &str) -> bool {
    let has = Command::new("cargo")
        .args(["fmt", "--version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !has {
        eprintln!("SKIP: {test} needs rustfmt");
    }
    has
}

/// Whether giong could use the build sandbox here, by what it said of a build
/// in it: a kernel may have no Landlock. With `GIONG_E2E_SANDBOX=1` that is a
/// failure and not a skip.
pub fn sandbox_worked(test: &str, said: &str) -> bool {
    let works = !said.contains("GIONG-E5052");
    if !works {
        let must = std::env::var_os("GIONG_E2E_SANDBOX").is_some_and(|v| v != "0");
        assert!(!must, "{test}: GIONG_E2E_SANDBOX is set, and {said}");
        eprintln!("SKIP: {test}: {said}");
    }
    works
}

/// A process that exits while another one still holds its stdout (here a
/// background `sleep` it started) is read in full, without waiting for the
/// pipe to close: what a parallel test's child does to giong's pipes on
/// macOS.
#[cfg(unix)]
#[test]
fn output_is_kept_when_another_process_holds_the_pipe() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "printf '{\"ok\":true}\\n'; sleep 30 &"]);
    let out = run_with_timeout(cmd, None, Duration::from_secs(20), &[]);
    assert_eq!(out.status.map(|s| s.success()), Some(true));
    assert_eq!(out.stdout, "{\"ok\":true}\n");
    assert!(out.elapsed < Duration::from_secs(10), "{:?}", out.elapsed);
}
