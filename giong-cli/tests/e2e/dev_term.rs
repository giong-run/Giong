//! What a person sees and can do while `giong dev` runs in a terminal, on a
//! real pseudo terminal: colours, a request as one row, cargo's progress, the
//! keys. What matters as much: a pipe gets what it always got, no request
//! drives the terminal, and the terminal is the shell's again whenever
//! `giong dev` is not in its foreground.
//!
//! As in `dev_ctl`, the service is std-only and every test has its own
//! `GIONG_HOME`. A test waits for what it expects on the screen; nothing here
//! counts on how long a build takes.

// openpty, and making the terminal the child's own.
#![allow(unsafe_code)]

use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::dev_ctl::{alive, wait_for};
use crate::harness::*;

/// Logs each request as giong-web's `Logger` does, after a line that is no
/// JSON, and answers it with its pid.
const SERVICE: &str = r##"use std::io::{Read, Write};
fn main() {
    let l = std::net::TcpListener::bind(std::env::var("LISTEN").unwrap()).unwrap();
    println!("a line of the service");
    for mut s in l.incoming().flatten() {
        let mut head = [0u8; 1024];
        let n = s.read(&mut head).unwrap_or(0);
        let head = String::from_utf8_lossy(&head[..n]).into_owned();
        // giong dev only connects, to see whether the service listens.
        let Some(path) = head.split(' ').nth(1) else { continue };
        let ts = "2026-11-13T08:40:01.123456Z";
        let (level, path, status, error) = match path {
            "/hostile" => ("info", r"/\u001b[2J\u001b]0;owned\u0007\u009b31m", 404, ""),
            "/fail" => ("error", path, 500, r#","error":{"code":"GIONG-E1200","detail":"Internal Server Error","cause":"disk\u001b[2J full"}"#),
            _ => ("info", path, 200, ""),
        };
        println!(r#"{{"ts":"{ts}","level":"{level}","event":"request","method":"GET","path":"{path}","route":null,"status":{status},"duration_us":1530,"bytes":3,"request_id":null,"peer":null,"worker":0{error}}}"#);
        let _ = write!(s, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}", std::process::id());
    }
}
"##;

/// A build script that waits while `$E2E_GATE/closed` exists, and says which
/// process it is.
const GATE: &str = r#"fn main() {
    let gate = std::path::PathBuf::from(std::env::var("E2E_GATE").unwrap());
    let cargo = std::os::unix::process::parent_id();
    std::fs::write(gate.join("cargo"), cargo.to_string()).unwrap();
    std::fs::write(gate.join("script"), std::process::id().to_string()).unwrap();
    let closed = gate.join("closed");
    while closed.exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
"#;

/// A build script that asks at the terminal which of what the file `what` names
/// it is to take, and asks nothing when that is `nothing`.
const ASKS: &str = r#"use std::io::{BufRead, Write};
fn main() {
    println!("cargo:rerun-if-changed=what");
    let gate = std::path::PathBuf::from(std::env::var("E2E_GATE").unwrap());
    let cargo = std::os::unix::process::parent_id();
    std::fs::write(gate.join("cargo"), cargo.to_string()).unwrap();
    std::fs::write(gate.join("script"), std::process::id().to_string()).unwrap();
    let what = std::fs::read_to_string("what").unwrap();
    if what == "nothing" {
        return;
    }
    let tty = || std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").unwrap();
    write!(tty(), "Which {what}? ").unwrap();
    let mut answer = String::new();
    std::io::BufReader::new(tty()).read_line(&mut answer).unwrap();
    writeln!(tty(), "the script got {}", answer.trim()).unwrap();
}
"#;

/// What giong dev says before it runs a build again that has to ask.
const AGAIN: &str = "giong dev:\u{1b}[0m the build asks for something at the terminal: again, so \
                     that it can be answered\n";

/// Where no git server is.
const SECRET: &str = "http://127.0.0.1:1/secret";

struct Project {
    dir: TempDir,
    /// `GIONG_HOME`. In the project the build store is off, and with it what is
    /// done for the store before a build.
    home: PathBuf,
    gate: TempDir,
    port: u16,
}

impl Project {
    fn new(tag: &str) -> Project {
        let dir = TempDir::new(tag);
        new_package(&dir, "seen", "");
        dir.write("src/main.rs", SERVICE);
        let port = free_port();
        dir.write(".env.example", &format!("LISTEN=127.0.0.1:{port}\n"));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let gate = TempDir::new("term-gate");
        Project {
            dir,
            home,
            gate,
            port,
        }
    }

    /// One that needs a package in git, whose server asks for a password: `git`
    /// is the script `asks`. Like a person's, it has the build store on.
    fn with_a_git_that_asks(tag: &str, asks: &str) -> Project {
        let mut p = Project::new(tag);
        p.home = p.gate.join("home");
        let manifest = p.dir.read("Cargo.toml");
        p.dir.write(
            "Cargo.toml",
            &format!("{manifest}\n[dependencies]\nsecret = {{ git = \"{SECRET}\" }}\n"),
        );
        p.git_is(asks);
        p
    }

    /// Has cargo fetch with a `git` that is the script `asks`.
    fn git_is(&self, asks: &str) {
        fake_tool(
            &self.gate.join("bin"),
            "git",
            &format!("case \"$*\" in *fetch*)\n{asks}\nesac\necho 'git version 2.40.0'"),
            "",
        );
    }

    /// `giong`, with the git of [`Project::git_is`].
    fn with_its_git(&self, cmd: &mut Command) {
        cmd.env("PATH", path_with(&self.gate.join("bin")))
            .env("CARGO_HOME", self.gate.join("cargo"))
            .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true")
            .env("CARGO_NET_RETRY", "0");
    }

    /// `program` in the project, as a person's shell would start it.
    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(self.dir.path())
            .env("GIONG_HOME", &self.home)
            .env("E2E_GATE", self.gate.path())
            .env("TERM", "xterm-256color");
        for name in NOT_IN_A_SHELL.iter().chain(&["NO_COLOR", "LISTEN"]) {
            cmd.env_remove(name);
        }
        cmd
    }

    fn get(&self, path: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\n\r\n").as_bytes())
            .unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out.rsplit("\r\n\r\n").next().unwrap_or("").to_string()
    }

    /// `giong dev wait`: only a runner that runs answers it.
    fn runner_answers(&self) {
        let out = giong(["dev", "wait", "--json"])
            .dir(self.dir.path())
            .env("GIONG_HOME", &self.home)
            .timeout(Duration::from_secs(150))
            .run();
        out.expect_code(0);
    }

    fn state(&self) -> giong_json::Value {
        giong_json::parse(&self.dir.read(".giong/dev.json")).unwrap()
    }
}

/// Opens the gate, so that no build script waits on, and stops the runner.
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.gate.join("closed"));
        let _ = giong(["dev", "stop"])
            .dir(self.dir.path())
            .env("GIONG_HOME", &self.home)
            .timeout(Duration::from_secs(90))
            .run();
    }
}

/// A program in a terminal of its own, 100 columns wide.
struct Terminal {
    child: Child,
    master: File,
    /// The other end, to look at the terminal with. macOS takes it away from
    /// everyone when the program that was started here ends: what is looked at
    /// after `giong dev` needs a shell around it, as a person has.
    slave: File,
    screen: Arc<Mutex<Vec<u8>>>,
    /// How much of the screen the test has looked at.
    seen: usize,
}

impl Terminal {
    fn start(cmd: Command) -> Terminal {
        Terminal::start_into(None, cmd)
    }

    /// With standard output somewhere else than in the terminal, when it is
    /// given.
    fn start_into(output: Option<File>, mut cmd: Command) -> Terminal {
        let (master, slave) = pty();
        let end = || Stdio::from(slave.try_clone().unwrap());
        cmd.stdin(end())
            .stdout(output.map_or_else(end, Stdio::from))
            .stderr(end());
        // SAFETY: only async signal safe calls between fork and exec: a new
        // session, with the terminal on standard input as its own.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        let screen = Arc::new(Mutex::new(Vec::new()));
        let (mut from, to) = (master.try_clone().unwrap(), Arc::clone(&screen));
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = from.read(&mut chunk) {
                to.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        });
        Terminal {
            child,
            master,
            slave,
            screen,
            seen: 0,
        }
    }

    /// What is on the screen since the test last looked. A terminal shows a
    /// line end as two bytes.
    fn new_text(&self) -> String {
        let screen = self.screen.lock().unwrap();
        String::from_utf8_lossy(&screen[self.seen..]).replace("\r\n", "\n")
    }

    /// Waits until `text` is on the screen, below what the test has looked
    /// at, and gives everything from there to its end.
    fn wait(&mut self, text: &str) -> String {
        let start = Instant::now();
        loop {
            {
                let screen = self.screen.lock().unwrap();
                // As the terminal gets it.
                let wanted = text.replace('\n', "\r\n");
                let new = &screen[self.seen..];
                if let Some(at) = new
                    .windows(wanted.len())
                    .position(|w| w == wanted.as_bytes())
                {
                    let end = at + wanted.len();
                    let found = String::from_utf8_lossy(&new[..end]).replace("\r\n", "\n");
                    self.seen += end;
                    return found;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "{text:?} did not come; since then:\n{:?}",
                self.new_text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn types(&mut self, text: &str) {
        self.master.write_all(text.as_bytes()).unwrap();
    }

    /// How the terminal is set up.
    fn settings(&self) -> String {
        // SAFETY: an all-zero termios, which holds only numbers, is valid,
        // and tcgetattr fills it.
        let t = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(self.slave.as_raw_fd(), &mut t), 0);
            t
        };
        format!(
            "{:x} {:x} {:x} {:x} {:?}",
            t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag, t.c_cc
        )
    }

    /// Waits for the program to end; its exit code.
    fn ends(&mut self) -> Option<i32> {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "it did not end; since then:\n{:?}",
                self.new_text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Terminal {
    /// `giong dev` ends its service when it is told to end. A service whose
    /// `giong dev` was killed goes on, and nobody would end it.
    fn drop(&mut self) {
        let start = Instant::now();
        if let Ok(None) = self.child.try_wait() {
            let _ = Command::new("kill")
                .arg(self.child.id().to_string())
                .status();
        }
        while let Ok(None) = self.child.try_wait() {
            if start.elapsed() > Duration::from_secs(10) {
                let _ = self.child.kill();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Both ends of a new terminal, neither open in what other tests start.
fn pty() -> (File, File) {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty writes the two descriptors and reads the size; the
    // settings and the name may be null. Both descriptors are new, and are
    // owned by the files made of them.
    unsafe {
        let none = std::ptr::null_mut();
        // `*mut` is what macOS takes, and Linux takes it as `*const`.
        let size = std::ptr::addr_of_mut!(size);
        let made = libc::openpty(&mut master, &mut slave, none, none.cast(), size);
        assert_eq!(made, 0, "openpty: {}", std::io::Error::last_os_error());
        for fd in [master, slave] {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        let own = |fd| File::from(OwnedFd::from_raw_fd(fd));
        (own(master), own(slave))
    }
}

/// Both ends of a pipe that is full: a write to it waits until somebody reads.
fn full_pipe() -> (File, File) {
    let mut ends = [-1; 2];
    // SAFETY: pipe writes the two descriptors; both are new, and are owned by
    // the files made of them.
    let (from, mut to) = unsafe {
        let made = libc::pipe(ends.as_mut_ptr());
        assert_eq!(made, 0, "pipe: {}", std::io::Error::last_os_error());
        ends.map(|fd| File::from(OwnedFd::from_raw_fd(fd))).into()
    };
    let set = |file: &File, command, value: i32| {
        // SAFETY: both commands take a number and touch no memory.
        assert_ne!(unsafe { libc::fcntl(file.as_raw_fd(), command, value) }, -1);
    };
    for end in [&from, &to] {
        set(end, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    set(&to, libc::F_SETFL, libc::O_NONBLOCK);
    // One byte at a time: a longer write fails while there is still room.
    while to.write(b".").is_ok() {}
    set(&to, libc::F_SETFL, 0);
    (from, to)
}

/// The program that opens a browser, standing in for the system's: it writes
/// down what it was asked for.
fn fake_opener(p: &Project) -> std::ffi::OsString {
    let bin = p.gate.join("bin");
    let name = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let to = p.gate.join("opened");
    fake_tool(
        &bin,
        name,
        &format!(
            "echo \"$@\" > '{0}.new' && mv '{0}.new' '{0}'",
            to.display()
        ),
        "",
    );
    path_with(&bin)
}

const HINT: &str = "press h + Enter for the keys";

#[test]
fn a_person_sees_rows_and_uses_the_keys() {
    if !toolchain("a_person_sees_rows_and_uses_the_keys") {
        return;
    }
    let p = Project::new("term");
    let mut cmd = p.command("sh", &["-c"]);
    cmd.arg(
        "\"$E2E_GIONG\" dev --ui\n\
         echo \"left with $?\"\n\
         until [ -e \"$E2E_GATE/looked\" ]; do sleep 0.05; done\n",
    )
    .env("E2E_GIONG", GIONG)
    .env("PATH", fake_opener(&p))
    .env("DISPLAY", ":0");
    let mut t = Terminal::start(cmd);
    let before = t.settings();

    // The runner's lines: the prefix dim, ready green, the address bold.
    let start = t.wait(HINT);
    let ready = "\u{1b}[2mgiong dev:\u{1b}[0m \u{1b}[1m\u{1b}[32mready\u{1b}[0m in ";
    assert!(start.contains(ready), "{start:?}");
    let dashboard = "dashboard on \u{1b}[1m\u{1b}[36mhttp://127.0.0.1:";
    assert!(start.contains(dashboard), "{start:?}");
    assert!(start.contains("\na line of the service\n"), "{start:?}");
    assert_eq!(start.matches(HINT).count(), 1);

    // A request is one row, and the log keeps the line as it came.
    let first = p.get("/ok");
    t.wait("\u{1b}[2m08:40:01Z\u{1b}[0m GET /ok \u{1b}[32m200\u{1b}[0m \u{1b}[2m1.5 ms\u{1b}[0m\n");
    p.get("/hostile");
    let row = t.wait("1.5 ms\u{1b}[0m\n");
    assert!(
        row.contains("GET /\\u001b[2J\\u001b]0;owned\\u0007\\u009b31m \u{1b}[33m404"),
        "{row:?}"
    );
    p.get("/fail");
    let row = t.wait("GIONG-E1200: disk\\u001b[2J full\u{1b}[0m\n");
    assert!(row.contains("GET /fail \u{1b}[31m500\u{1b}[0m"), "{row:?}");
    let all = String::from_utf8_lossy(&t.screen.lock().unwrap()).into_owned();
    for alive in ["\u{1b}[2J", "\u{1b}]", "\u{7}", "\u{9b}"] {
        assert!(
            !all.contains(alive),
            "{alive:?} reached the terminal: {all:?}"
        );
    }
    let log = p.dir.read(".giong/dev.log");
    assert!(log.contains("{\"ts\":\"2026-11-13T08:40:01.123456Z\",\"level\":\"info\""));
    assert!(
        log.contains("\\u001b[2J") && !log.contains('\u{1b}'),
        "{log}"
    );

    // The keys. An empty line is no key, and its answer would come before
    // that of the next one.
    t.types("\nzz\u{1}\n");
    let said = t.wait("h + Enter lists them");
    assert!(said.contains("no key \"zz\\u0001\": "), "{said:?}");
    assert_eq!(said.matches("no key").count(), 1, "{said:?}");
    t.types("h\n");
    let list = t.wait("  h  this list");
    for key in ["  r  ", "  o  ", "  c  ", "  q  "] {
        assert!(list.contains(key), "{list:?}");
    }
    t.types("o\n");
    t.wait(&format!("opening http://127.0.0.1:{}", p.port));
    let start = Instant::now();
    while !p.gate.join("opened").exists() {
        assert!(start.elapsed() < Duration::from_secs(60), "nothing opened");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        p.gate.read("opened"),
        format!("http://127.0.0.1:{}\n", p.port)
    );
    t.types("c\n");
    t.wait("\u{1b}[H\u{1b}[2J");

    // r: another process of the same build.
    let build = p.state()["build"].clone();
    t.types("r\n");
    let again = t.wait("ready\u{1b}[0m in ");
    assert!(again.contains("the service starts again"), "{again:?}");
    assert!(!again.contains("building"), "{again:?}");
    assert_ne!(p.get("/ok"), first);
    assert_eq!(p.state()["build"], build);
    assert_eq!(p.state()["restarts"], 1);

    // q: the service and the runner end, the terminal is as it was, and what
    // was typed after it is still there for the shell.
    t.types("q\necho for the shell\n");
    t.wait("stopping");
    t.wait("left with 0\n");
    assert!(TcpStream::connect(("127.0.0.1", p.port)).is_err());
    assert!(!p.dir.join(".giong/dev.json").exists());
    assert_eq!(t.settings(), before);
    let mut left = [0u8; 100];
    let n = t.slave.read(&mut left).unwrap();
    assert_eq!(left[..n], *b"echo for the shell\n");
    p.gate.write("looked", "");
    assert_eq!(t.ends(), Some(0));
}

/// The address is the one the service has now, also when it moved since the
/// keys were first told of, or had none then.
#[test]
fn the_keys_know_where_the_service_is_now() {
    if !toolchain("the_keys_know_where_the_service_is_now") {
        return;
    }
    let p = Project::new("term-moves");
    p.dir.write(".env.example", "");
    let own = format!(".unwrap_or(\"127.0.0.1:{}\".into())", p.port);
    p.dir
        .write("src/main.rs", &SERVICE.replacen(".unwrap()", &own, 1));
    let mut cmd = p.command(GIONG, &["dev"]);
    cmd.env("PATH", fake_opener(&p)).env("DISPLAY", ":0");
    let mut t = Terminal::start(cmd);
    t.wait(HINT);
    t.types("o\n");
    t.wait("does not know the service's address: set LISTEN in .env");
    for port in [p.port, free_port()] {
        p.dir.write(".env", &format!("LISTEN=127.0.0.1:{port}\n"));
        t.wait(&format!("LISTEN is 127.0.0.1:{port} now"));
        t.wait("ready\u{1b}[0m in ");
        t.types("o\nh\n");
        let said = t.wait("  h  this list");
        for wanted in ["opening ", "  o  open "] {
            let wanted = format!("{wanted}http://127.0.0.1:{port}");
            assert!(said.contains(&wanted), "{wanted}: {said:?}");
        }
    }
    t.types("q\n");
    assert_eq!(t.ends(), Some(0));
}

/// A pipe, a file and CI get the bytes they always got: the service's lines
/// as they came, and the runner's without a colour, a progress line or a word
/// about keys.
#[test]
fn a_pipe_gets_what_it_always_got() {
    if !toolchain("a_pipe_gets_what_it_always_got") {
        return;
    }
    let p = Project::new("term-pipe");
    // The person is at the terminal on standard input alone.
    let (_master, slave) = pty();
    let (out, err) = (p.gate.join("out"), p.gate.join("err"));
    let mut child = p
        .command(GIONG, &["dev"])
        .stdin(slave)
        .stdout(File::create(&out).unwrap())
        .stderr(File::create(&err).unwrap())
        .spawn()
        .unwrap();
    let wait = |file: &str, text: &str| {
        let start = Instant::now();
        while !p.gate.read(file).contains(text) {
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "{text:?} did not come:\n{}",
                p.gate.read(file)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait("err", "watching ");
    for path in ["/ok", "/hostile", "/fail"] {
        p.get(path);
    }
    wait("out", "disk");
    let stopped = giong(["dev", "stop"])
        .dir(p.dir.path())
        .env("GIONG_HOME", &p.home)
        .run();
    stopped.expect_code(0);
    assert_eq!(child.wait().unwrap().code(), Some(0));

    let line = |level: &str, path: &str, status: u32, error: &str| {
        format!(
            "{{\"ts\":\"2026-11-13T08:40:01.123456Z\",\"level\":\"{level}\",\"event\":\"request\",\
             \"method\":\"GET\",\"path\":\"{path}\",\"route\":null,\"status\":{status},\
             \"duration_us\":1530,\"bytes\":3,\"request_id\":null,\"peer\":null,\"worker\":0{error}}}\n"
        )
    };
    let wanted = [
        "a line of the service\n".to_string(),
        line("info", "/ok", 200, ""),
        line(
            "info",
            "/\\u001b[2J\\u001b]0;owned\\u0007\\u009b31m",
            404,
            "",
        ),
        line(
            "error",
            "/fail",
            500,
            ",\"error\":{\"code\":\"GIONG-E1200\",\"detail\":\"Internal Server Error\",\
             \"cause\":\"disk\\u001b[2J full\"}",
        ),
    ]
    .concat();
    assert_eq!(p.gate.read("out"), wanted);
    assert_eq!(p.dir.read(".giong/dev.log"), wanted);
    // How long it took is the only thing that differs from run to run, and
    // that a build of more than 4 s is told of while it runs.
    let said: String = p
        .gate
        .read("err")
        .split_inclusive('\n')
        .filter(|l| !l.starts_with("giong dev: still building"))
        .map(|l| match (l.find(" in "), l.find(" s")) {
            (Some(from), Some(to)) if l.contains("built") || l.contains("ready") => {
                format!("{} in N{}", &l[..from], &l[to..])
            }
            _ => l.to_string(),
        })
        .collect();
    let dir = p.dir.path().display();
    let port = p.port;
    assert_eq!(
        said,
        format!(
            "giong dev: no LISTEN in --listen, the environment or .env: serving on .env.example's, \
             127.0.0.1:{port}\n\
             giong dev: this project's giong is older than 1.5, which cannot share giong dev's \
             sockets: each restart stops the old build first\n\
             giong dev: building\n\
             giong dev: built in N s\n\
             giong dev: ready in N s, on http://127.0.0.1:{port}\n\
             giong dev: watching {dir} for changes (Ctrl-C stops)\n\
             giong dev: giong dev stop asked to stop\n"
        )
    );
}

/// Who asks for no colours, or has a terminal that knows none, reads what a
/// pipe gets, and has the keys.
#[test]
fn without_colours_the_lines_are_as_in_a_pipe() {
    if !toolchain("without_colours_the_lines_are_as_in_a_pipe") {
        return;
    }
    for (name, value) in [("NO_COLOR", "1"), ("TERM", "dumb")] {
        let p = Project::new("term-plain");
        let mut cmd = p.command(GIONG, &["dev"]);
        cmd.env(name, value);
        let mut t = Terminal::start(cmd);
        t.wait(&format!("giong dev: {HINT}\n"));
        p.get("/ok");
        let line = t.wait("\"worker\":0}\n");
        assert!(
            line.starts_with("{\"ts\":\"2026-11-13T08:40:01.123456Z\""),
            "{line:?}"
        );
        // Nor the colours that the compiler gives its messages.
        p.dir
            .write("src/main.rs", "fn main() { let x: u32 = \"no\"; }\n");
        let failed = t.wait("nothing serves until the code compiles");
        assert!(failed.contains("mismatched types"), "{failed:?}");
        assert!(!failed.contains('\u{1b}'), "{name}: {failed:?}");
        t.types("c\n");
        if name == "TERM" {
            t.wait("this terminal cannot be cleared");
        } else {
            t.wait("\u{1b}[H\u{1b}[2J");
        }
        t.types("q\n");
        assert_eq!(t.ends(), Some(0));
    }
}

/// Ctrl-Z and `bg` give the terminal back to the shell: what is typed is the
/// shell's, and the system does not stop the runner for reading it (SIGTTIN).
/// After `fg` the keys work again.
#[test]
fn in_the_background_the_terminal_is_the_shells() {
    if !toolchain("in_the_background_the_terminal_is_the_shells") {
        return;
    }
    let p = Project::new("term-bg");
    // A shell that a person types in, which looks after its jobs by itself:
    // told to with `set -m` instead, the one of macOS (bash 3.2) does not come
    // back from a Ctrl-Z.
    let mut cmd = p.command("sh", &["-ic"]);
    cmd.arg(
        "\"$E2E_GIONG\" dev\n\
         bg\n\
         echo 'in the background'\n\
         until [ -e \"$E2E_GATE/typed\" ]; do sleep 0.05; done\n\
         read -r line; echo \"the shell got $line\"\n\
         read -r line; fg\n\
         echo \"left with $?\"\n",
    )
    .env("E2E_GIONG", GIONG)
    // What such a shell reads first.
    .env_remove("ENV");
    let mut t = Terminal::start(cmd);
    t.wait(HINT);
    // Ctrl-Z.
    t.types("\u{1a}");
    t.wait("in the background\n");
    p.runner_answers();
    let first = p.get("/ok");
    // The shell reads it only later, so the runner has all the time to do it
    // wrong: a read of its own now would stop it.
    t.types("r\n");
    p.runner_answers();
    p.gate.write("typed", "");
    t.wait("the shell got r\n");
    p.runner_answers();
    assert_eq!(p.get("/ok"), first, "the key was taken from the shell");

    t.types("go on\n");
    // Back in the foreground: until then the shell has the terminal.
    t.wait(" dev\n");
    t.types("r\n");
    t.wait("the service starts again");
    t.wait("ready\u{1b}[0m in ");
    assert_ne!(p.get("/ok"), first);
    t.types("q\n");
    t.wait("left with 0\n");
}

/// `giong dev | less`: the pager gets each key from the same terminal, which
/// gives no whole lines then, and giong dev leaves them all to it.
#[test]
fn the_keys_of_a_pager_are_its_own() {
    if !toolchain("the_keys_of_a_pager_are_its_own") {
        return;
    }
    let p = Project::new("term-pager");
    let mut cmd = p.command("sh", &["-c"]);
    cmd.arg(
        "until_there() { until [ -e \"$E2E_GATE/$1\" ]; do sleep 0.05; done; }\n\
         \"$E2E_GIONG\" dev | {\n\
         until_there page\n\
         stty -icanon -echo min 1 time 0 </dev/tty\n\
         : > \"$E2E_GATE/paging\"\n\
         until_there typed\n\
         dd bs=1 count=5 </dev/tty of=\"$E2E_GATE/got\" 2>/dev/null\n\
         echo 'the pager is done' >/dev/tty\n\
         cat >/dev/null\n\
         }\n",
    )
    .env("E2E_GIONG", GIONG);
    let mut t = Terminal::start(cmd);
    t.wait(HINT);
    p.gate.write("page", "");
    let start = Instant::now();
    while !p.gate.join("paging").exists() {
        assert!(start.elapsed() < Duration::from_secs(60), "no pager");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The pager reads only later: all the time to take one from it.
    t.types("q\nr\n!");
    p.runner_answers();
    p.gate.write("typed", "");
    t.wait("the pager is done");
    assert_eq!(p.gate.read("got"), "q\nr\n!");
    p.runner_answers();
}

/// `giong dev | less` with a first page that is full: the service's lines
/// wait for the pager, and the runner goes on with its own work.
#[test]
fn a_pipe_that_nobody_reads_holds_up_no_build() {
    if !toolchain("a_pipe_that_nobody_reads_holds_up_no_build") {
        return;
    }
    let p = Project::new("term-full");
    let (_pager, output) = full_pipe();
    let mut t = Terminal::start_into(Some(output), p.command(GIONG, &["dev"]));
    // The first line of the service waits already.
    t.wait(HINT);
    let first = p.get("/ok");
    let changed = SERVICE.replace("a line of the service", "another line");
    p.dir.write("src/main.rs", &changed);
    t.wait("ready\u{1b}[0m in ");
    let second = p.get("/ok");
    assert_ne!(second, first);
    t.types("r\n");
    t.wait("ready\u{1b}[0m in ");
    assert_ne!(p.get("/ok"), second);
    t.types("q\n");
    assert_eq!(t.ends(), Some(0));
}

/// The end of input (Ctrl-D) ends the keys and nothing else.
#[test]
fn the_end_of_input_ends_only_the_keys() {
    if !toolchain("the_end_of_input_ends_only_the_keys") {
        return;
    }
    let p = Project::new("term-eof");
    let mut t = Terminal::start(p.command(GIONG, &["dev"]));
    t.wait(HINT);
    t.types("\u{4}");
    t.wait("the keys are off");
    p.runner_answers();
    let first = p.get("/ok");
    assert!(first.parse::<u32>().is_ok(), "{first}");
}

/// A long build shows cargo's progress on one line, which is gone when it
/// ends; `q` ends the build of a save.
#[test]
fn a_long_build_shows_its_progress_and_q_ends_it() {
    if !toolchain("a_long_build_shows_its_progress_and_q_ends_it") {
        return;
    }
    let p = Project::new("term-progress");
    p.dir.write("build.rs", GATE);
    p.gate.write("closed", "");
    let mut t = Terminal::start(p.command(GIONG, &["dev"]));
    let start = t.wait("compiling ");
    assert!(
        start.ends_with("\r\u{1b}[K\u{1b}[2mgiong dev: \u{1b}[0mcompiling "),
        "{start:?}"
    );
    assert_eq!(p.state()["build"]["state"], "building");
    // build.rs is compiled, then it runs and waits. Redrawn while cargo says
    // nothing new: the seconds go on.
    t.wait("seen(build)");
    t.wait(" s)\u{1b}[0m\r\u{1b}[K");
    std::fs::remove_file(p.gate.join("closed")).unwrap();
    let rest = t.wait("built in ");
    assert!(
        rest.ends_with("\r\u{1b}[K\u{1b}[2mgiong dev:\u{1b}[0m built in "),
        "{rest:?}"
    );
    let after = t.wait(HINT);
    assert!(!after.contains("\u{1b}[K"), "{after:?}");

    p.gate.write("closed", "");
    p.dir.write("src/main.rs", &(SERVICE.to_string() + "\n"));
    // A line of the service that comes meanwhile stands above the progress.
    t.wait("compiling ");
    p.get("/ok");
    let row = t.wait("GET /ok ");
    assert!(
        row.ends_with("\r\u{1b}[K\u{1b}[2m08:40:01Z\u{1b}[0m GET /ok "),
        "{row:?}"
    );
    t.wait("compiling ");
    t.types("q\n");
    t.wait("stopping");
    assert_eq!(t.ends(), Some(0));
}

/// `q` ends the wait for a toolchain that rustup installs, also for one that the
/// project named while the one before it was installed. No key is read during
/// the build after it.
#[test]
fn q_ends_an_install_after_another() {
    if !toolchain("q_ends_an_install_after_another") {
        return;
    }
    let p = Project::new("term-installs");
    let fake = fake_tool(
        &p.gate.join("tool"),
        "cargo",
        r#"[ "$1" = metadata ] && [ -e "$E2E_GATE/installs" ] || exec "$REAL_CARGO" "$@"
echo . >> "$E2E_GATE/count"
n=$(($(wc -l < "$E2E_GATE/count")))
echo "info: syncing channel updates for number $n" >&2
while [ ! -e "$E2E_GATE/installed-$n" ]; do sleep 0.05; done
exec "$REAL_CARGO" "$@""#,
        "",
    );
    let real = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = p.command(GIONG, &["dev"]);
    cmd.env("CARGO", &fake).env("REAL_CARGO", real);
    let mut t = Terminal::start(cmd);
    t.wait(HINT);
    p.gate.write("installs", "");
    let named = p
        .dir
        .write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.99.0\"\n");
    t.wait("syncing channel updates for number 1");
    // (Another one by being gone: no cargo of the test's looks for it.)
    std::fs::remove_file(named).unwrap();
    p.gate.write("installed-1", "");
    t.wait("syncing channel updates for number 2");
    t.types("q\n");
    t.wait("stopping");
    assert_eq!(t.ends(), Some(0));
}

/// `giong dev stop` ends the first build in a terminal too, also one that asks
/// there: its cargo is in the group of giong dev then. What else is in that
/// group, as a second program of the script that started it, goes on.
#[test]
fn a_stop_ends_the_first_build_and_nothing_beside_it() {
    if !toolchain("a_stop_ends_the_first_build_and_nothing_beside_it") {
        return;
    }
    for asks in [false, true] {
        let p = Project::new("term-stop-first");
        p.dir.write("build.rs", if asks { ASKS } else { GATE });
        p.dir.write("what", "tree");
        p.gate.write("closed", "");
        let script = "sleep 300 & echo $! > \"$E2E_GATE/beside\"\n\"$1\" dev\n\
                      echo \"ended: $?\"\nread -r _";
        let mut t = Terminal::start(p.command("sh", &["-c", script, "sh", GIONG]));
        if asks {
            t.wait(AGAIN);
            t.wait("Which tree? ");
        } else {
            t.wait("compiling ");
        }
        let pid = |name: &str| p.gate.read(name).trim().parse::<u32>().unwrap();
        wait_for("the build script", Duration::from_secs(120), || {
            std::fs::read_to_string(p.gate.join("script")).is_ok_and(|s| !s.is_empty())
        });
        assert!(alive(pid("script")));
        let out = giong(["dev", "stop"])
            .dir(p.dir.path())
            .env("GIONG_HOME", &p.home)
            .run();
        out.expect_code(0);
        t.wait("ended: 0");
        // giong dev waits for the cargo that started it.
        wait_for("the build script to end", Duration::from_secs(30), || {
            !alive(pid("script"))
        });
        assert!(alive(pid("beside")), "what ran beside giong dev was ended");
        let _ = Command::new("kill").arg(pid("beside").to_string()).status();
    }
}

/// A stop while git asks for a password: git has switched off what shows the
/// letters typed, and is given the time to switch it on again.
#[test]
fn a_stop_while_a_password_is_asked_leaves_the_terminal_as_it_was() {
    if !toolchain("a_stop_while_a_password_is_asked_leaves_the_terminal_as_it_was") {
        return;
    }
    let p = Project::new("term-stop-password");
    // In place of git: a program that cargo started, which has the terminal.
    // Its `kill` says nothing when the `sleep` has ended already: by then nobody
    // may read what it says, and that would end it.
    p.dir.write(
        "build.rs",
        r#"fn main() {
    let asks = "trap 'kill $! 2>/dev/null; stty echo </dev/tty; exit' TERM\nstty -echo </dev/tty\n\
                sleep 300 &\n: > \"$E2E_GATE/asks\"\nwait";
    std::process::Command::new("sh").args(["-c", asks]).status().unwrap();
}
"#,
    );
    let script = "read -r _\n\"$1\" dev\necho \"ended: $?\"\nread -r _";
    let mut t = Terminal::start(p.command("sh", &["-c", script, "sh", GIONG]));
    let before = t.settings();
    t.types("\n");
    wait_for("the question", Duration::from_secs(120), || {
        p.gate.join("asks").exists()
    });
    assert_ne!(t.settings(), before);
    let out = giong(["dev", "stop"])
        .dir(p.dir.path())
        .env("GIONG_HOME", &p.home)
        .run();
    out.expect_code(0);
    t.wait("ended: 0");
    wait_for("the terminal", Duration::from_secs(10), || {
        t.settings() == before
    });
}

/// A `SIGTERM` to the runner alone, as an editor sends, ends the cargo of the
/// first build with it, also of one that asks for something: its lock on the
/// build directory would keep the next one waiting.
#[test]
fn a_runner_that_is_told_to_end_takes_its_first_build_with_it() {
    if !toolchain("a_runner_that_is_told_to_end_takes_its_first_build_with_it") {
        return;
    }
    for asks in [false, true] {
        let p = Project::new("term-first-build");
        p.dir.write("build.rs", if asks { ASKS } else { GATE });
        p.dir.write("what", "tree");
        p.gate.write("closed", "");
        let script = "\"$1\" dev\necho \"ended: $?\"\nread -r _";
        let mut t = Terminal::start(p.command("sh", &["-c", script, "sh", GIONG]));
        if asks {
            t.wait(AGAIN);
            t.wait("Which tree? ");
        } else {
            wait_for("the build script", Duration::from_secs(120), || {
                std::fs::read_to_string(p.gate.join("script")).is_ok_and(|s| !s.is_empty())
            });
        }
        let cargo = p.gate.read("cargo").trim().parse::<u32>().unwrap();
        assert!(alive(cargo));
        let runner = p.state()["pid"].as_u64().unwrap();
        let told = Command::new("kill").arg(runner.to_string()).status();
        assert!(told.unwrap().success());
        // 128 and the number of the signal.
        t.wait("ended: 143");
        wait_for("the end of cargo", Duration::from_secs(10), || {
            !alive(cargo)
        });
    }
}

/// What `giong dev --background` builds has no terminal, though the command
/// was typed at one: git finds nobody to ask for a password and says so. Asking
/// from a group that is not the terminal's, it was stopped by the kernel, and
/// the build with it, without end.
#[test]
fn a_build_in_the_background_finds_no_terminal_to_ask_at() {
    if !toolchain("a_build_in_the_background_finds_no_terminal_to_ask_at") {
        return;
    }
    let p = Project::new("term-bg-asks");
    p.dir.write(
        "build.rs",
        r#"use std::io::Read;
fn main() {
    let gate = std::path::PathBuf::from(std::env::var("E2E_GATE").unwrap());
    let found = match std::fs::File::open("/dev/tty") {
        Ok(mut tty) => {
            std::fs::write(gate.join("asks"), "").unwrap();
            format!("{:?}", tty.read(&mut [0]))
        }
        Err(_) => "nobody".to_string(),
    };
    std::fs::write(gate.join("found"), found).unwrap();
}
"#,
    );
    let script = "\"$1\" dev --background\necho \"ended: $?\"\nread -r _";
    let mut t = Terminal::start(p.command("sh", &["-c", script, "sh", GIONG]));
    t.wait("giong dev runs in the background");
    t.wait("ended: 0");
    assert_eq!(p.gate.read("found"), "nobody");
}

/// The same before the build: a project without a `Cargo.lock` gets one first,
/// for the build store, and git may ask then too. What git says of it is told.
#[test]
fn a_lock_written_in_the_background_finds_no_terminal_to_ask_at() {
    if !toolchain("a_lock_written_in_the_background_finds_no_terminal_to_ask_at") {
        return;
    }
    let p = Project::with_a_git_that_asks(
        "term-bg-lock",
        "echo \"$PPID\" >>\"$E2E_GATE/asked\"\n\
         { read -r answer </dev/tty; } 2>/dev/null && exit 0\n\
         echo \"fatal: could not read Username for 'http://127.0.0.1:1': No such device\" >&2\n\
         exit 128;;",
    );
    let script = "\"$1\" dev --background\necho \"ended: $?\"\nread -r _";
    let mut cmd = p.command("sh", &["-c", script, "sh", GIONG]);
    p.with_its_git(&mut cmd);
    let mut t = Terminal::start(cmd);
    t.wait("fatal: could not read Username");
    t.wait("run cargo fetch once in a terminal");
    t.wait("ended: ");
    // Nothing is built then, which would only fetch again.
    assert_eq!(p.gate.read("asked").lines().count(), 1);
}

/// In the foreground git may ask then, and `giong dev stop` ends that at once,
/// with the terminal as it was.
#[test]
fn a_stop_while_git_asks_before_the_build_leaves_the_terminal_as_it_was() {
    if !toolchain("a_stop_while_git_asks_before_the_build_leaves_the_terminal_as_it_was") {
        return;
    }
    let p = Project::with_a_git_that_asks(
        "term-stop-lock",
        "trap 'kill $! 2>/dev/null; stty echo </dev/tty; exit 1' TERM\nstty -echo </dev/tty\n\
         sleep 300 &\n: > \"$E2E_GATE/asks\"\nwait;;",
    );
    let script = "read -r _\n\"$1\" dev\necho \"ended: $?\"\nread -r _";
    let mut cmd = p.command("sh", &["-c", script, "sh", GIONG]);
    p.with_its_git(&mut cmd);
    let mut t = Terminal::start(cmd);
    let before = t.settings();
    t.types("\n");
    wait_for("the question", Duration::from_secs(120), || {
        p.gate.join("asks").exists()
    });
    assert_ne!(t.settings(), before);
    let out = giong(["dev", "stop"])
        .dir(p.dir.path())
        .env("GIONG_HOME", &p.home)
        .run();
    out.expect_code(0);
    t.wait("ended: 0");
    wait_for("the terminal", Duration::from_secs(10), || {
        t.settings() == before
    });
}

/// A build script says how far it is at the terminal, as cargo shows nothing of
/// what it prints: after a save too, when it runs on a leash.
#[test]
fn a_build_script_writes_to_the_terminal_after_a_save_too() {
    if !toolchain("a_build_script_writes_to_the_terminal_after_a_save_too") {
        return;
    }
    let p = Project::new("term-script-says");
    p.dir.write(
        "build.rs",
        r#"use std::io::Write;
fn main() {
    println!("cargo:rerun-if-changed=what");
    let what = std::fs::read_to_string("what").unwrap();
    let mut tty = std::fs::OpenOptions::new().write(true).open("/dev/tty").unwrap();
    // In one piece: a line of the progress may come between two.
    tty.write_all(format!("the script makes {what}\n").as_bytes()).unwrap();
}
"#,
    );
    p.dir.write("what", "one");
    let mut t = Terminal::start(p.command(GIONG, &["dev"]));
    t.wait("the script makes one\n");
    t.wait(HINT);
    p.dir.write("what", "two");
    t.wait("the script makes two\n");
    t.wait("ready");
}

/// A build script that asks a person is answered, in the first build and after a
/// save. The build runs where it may only write, so the kernel stops it: it is
/// built again where it is answered. The question stays on the line where the
/// progress would be drawn, and the keys leave the answer to it.
#[test]
fn a_question_of_a_build_script_stays_and_is_answered() {
    if !toolchain("a_question_of_a_build_script_stays_and_is_answered") {
        return;
    }
    let p = Project::new("term-script-asks");
    p.dir.write("build.rs", ASKS);
    p.dir.write("what", "tree");
    let mut t = Terminal::start(p.command(GIONG, &["dev"]));
    for (what, answer) in [("tree", "oak"), ("bird", "owl")] {
        if what != "tree" {
            p.dir.write("what", what);
        }
        t.wait(AGAIN);
        t.wait(&format!("Which {what}? "));
        // The progress is drawn once a second.
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(t.new_text(), "");
        t.types(&format!("{answer}\n"));
        let asked = t.wait(&format!("the script got {answer}\n"));
        assert!(!asked.contains("no key"), "{asked:?}");
        t.wait("ready");
    }
    // The keys are read again.
    t.types("q\n");
    t.wait("stopping");
    assert_eq!(t.ends(), Some(0));
}

/// A save that takes the question out of a build script ends the build that
/// waits for the answer: nobody may sit at that terminal, as at an agent's.
#[test]
fn a_question_that_a_save_takes_back_needs_no_answer() {
    if !toolchain("a_question_that_a_save_takes_back_needs_no_answer") {
        return;
    }
    let p = Project::new("term-asks-no-more");
    p.dir.write("build.rs", ASKS);
    p.dir.write("what", "nothing");
    let mut t = Terminal::start(p.command(GIONG, &["dev"]));
    t.wait(HINT);
    p.dir.write("what", "bird");
    t.wait(AGAIN);
    t.wait("Which bird? ");
    p.dir.write("what", "nothing");
    t.wait("ready");
    p.runner_answers();
}

/// A build that has to ask while the shell has giong dev in the background waits
/// for `fg`, and what served goes on serving: the kernel would stop all of giong
/// dev, the service too.
#[test]
fn a_question_in_the_background_waits_and_the_service_serves() {
    if !toolchain("a_question_in_the_background_waits_and_the_service_serves") {
        return;
    }
    let p = Project::new("term-bg-asks");
    p.dir.write("build.rs", ASKS);
    p.dir.write("what", "nothing");
    let mut cmd = p.command("sh", &["-ic"]);
    cmd.arg(
        "\"$E2E_GIONG\" dev\n\
         bg\n\
         echo 'in the background'\n\
         until [ -e \"$E2E_GATE/fg\" ]; do sleep 0.05; done\n\
         fg\n\
         echo \"left with $?\"\n",
    )
    .env("E2E_GIONG", GIONG)
    .env_remove("ENV");
    let mut t = Terminal::start(cmd);
    t.wait(HINT);
    t.types("\u{1a}");
    t.wait("in the background\n");
    let first = p.get("/ok");
    p.dir.write("what", "bird");
    t.wait("again when giong dev is brought back to it (fg)\n");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(p.get("/ok"), first);
    p.gate.write("fg", "");
    t.wait("Which bird? ");
    t.types("owl\n");
    t.wait("the script got owl\n");
    t.wait("ready");
    t.types("q\n");
    t.wait("left with 0\n");
}

/// While that build waits, somebody may add a dependency, and with it the line
/// that has the project built in the sandbox: that dependency's build script is
/// not run outside it.
#[cfg(target_os = "linux")]
#[test]
fn a_build_that_waited_for_the_terminal_goes_by_the_line_of_the_sandbox() {
    let test = "a_build_that_waited_for_the_terminal_goes_by_the_line_of_the_sandbox";
    if !toolchain(test) || !crate::build_sandbox::sandbox_here(test) {
        return;
    }
    let p = Project::new("term-bg-sandbox");
    p.git_is("read -r answer </dev/tty; exit 1;;");
    let mut cmd = p.command("sh", &["-ic"]);
    cmd.arg(
        "\"$E2E_GIONG\" dev\n\
         bg\n\
         echo 'in the background'\n\
         until [ -e \"$E2E_GATE/fg\" ]; do sleep 0.05; done\n\
         fg\n",
    )
    .env("E2E_GIONG", GIONG)
    .env_remove("GIONG_BUILD_SANDBOX")
    .env_remove("ENV");
    p.with_its_git(&mut cmd);
    let mut t = Terminal::start(cmd);
    t.wait(HINT);
    t.types("\u{1a}");
    t.wait("in the background\n");
    let manifest = p.dir.read("Cargo.toml");
    let depends = |on: &str| {
        let text = format!("{manifest}\n[dependencies]\n{on}\n");
        p.dir.write("Cargo.toml", &text);
    };
    depends(&format!("secret = {{ git = \"{SECRET}\" }}"));
    t.wait("again when giong dev is brought back to it (fg)\n");
    let outside = p.gate.join("outside");
    p.dir.write(
        "new/Cargo.toml",
        "[package]\nname = \"new\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    p.dir.write("new/src/lib.rs", "");
    p.dir.write(
        "new/build.rs",
        &format!("fn main() {{ let _ = std::fs::write({outside:?}, \"\"); }}\n"),
    );
    depends("new = { path = \"new\" }\n[package.metadata.giong]\nbuild-sandbox = true");
    p.gate.write("fg", "");
    t.wait("building in the sandbox");
    t.wait("ready");
    assert!(!outside.exists());
    p.runner_answers();
}

/// Nobody is asked anything for what `--warm` builds ahead: when a build has to
/// ask, that is the end of it, and giong dev says so. It waited for good, with
/// the locks that the person's own cargo needs.
#[test]
fn what_is_built_ahead_does_not_wait_for_an_answer() {
    if !toolchain("what_is_built_ahead_does_not_wait_for_an_answer") {
        return;
    }
    let p = Project::new("term-warm-asks");
    let manifest = p.dir.read("Cargo.toml");
    p.dir.write(
        "Cargo.toml",
        &format!("{manifest}\n[dev-dependencies]\nasks = {{ path = \"asks\" }}\n"),
    );
    p.dir.write(
        "asks/Cargo.toml",
        "[package]\nname = \"asks\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    p.dir.write("asks/src/lib.rs", "");
    p.dir.write(
        "asks/build.rs",
        r#"use std::io::{Read, Write};
fn main() {
    let gate = std::path::PathBuf::from(std::env::var("E2E_GATE").unwrap());
    let mut asks = std::fs::OpenOptions::new().create(true).append(true)
        .open(gate.join("asks")).unwrap();
    writeln!(asks, "{}", std::process::id()).unwrap();
    let _ = std::fs::File::open("/dev/tty").unwrap().read(&mut [0]);
}
"#,
    );
    let mut t = Terminal::start(p.command(GIONG, &["dev", "--warm"]));
    t.wait(HINT);
    t.wait("what --warm builds ahead asks for something at the terminal, and was ended");
    assert_eq!(p.state()["warm"]["state"], "failed");
    // Not once more for the tests: that is the pid of one script. Its cargo is
    // waited for, and it has the lowest priority to die with.
    let script = p.gate.read("asks").trim().parse().unwrap();
    wait_for("the script to end", Duration::from_secs(30), || {
        !alive(script)
    });
    t.types("q\n");
    assert_eq!(t.ends(), Some(0));
}

/// Why git asks once more is on the screen before it does, also in a terminal
/// without colours, and what it said last only with the error of cargo.
#[test]
fn what_git_says_between_two_questions_is_shown() {
    if !toolchain("what_git_says_between_two_questions_is_shown") {
        return;
    }
    for plain in [false, true] {
        let p = Project::with_a_git_that_asks(
            "term-git-says",
            "until rm \"$E2E_GATE/ask\" 2>/dev/null; do sleep 0.05; done\n\
             printf 'Password for e2e: ' >/dev/tty\n\
             read -r answer </dev/tty\n\
             echo \"$answer\" >>\"$E2E_GATE/answers\"\n\
             echo \"error: unable to read askpass response from e2e\" >&2\n\
             echo \"fatal: Authentication failed for e2e: $answer\" >&2\n\
             exit 128;;",
        );
        let mut cmd = p.command(GIONG, &["dev"]);
        p.with_its_git(&mut cmd);
        cmd.env("CARGO_NET_RETRY", "1");
        if plain {
            cmd.env("NO_COLOR", "1").env_remove("CARGO_TERM_COLOR");
        } else {
            cmd.env("CARGO_TERM_COLOR", "always");
        }
        let mut t = Terminal::start(cmd);
        // It asks once the test has seen what stands before the question.
        let asks_after = |t: &mut Terminal, text: &str| {
            t.wait(text);
            p.gate.write("ask", "");
            t.wait("Password for e2e: ");
        };
        let updates = format!("updating git repository `{SECRET}`");
        asks_after(&mut t, &updates);
        t.wait("again, so that it can be answered\n");
        asks_after(&mut t, &updates);
        t.types("one\n");
        asks_after(&mut t, "fatal: Authentication failed for e2e: one");
        t.types("two\n");
        let failed = t.wait("run cargo fetch once in a terminal");
        let two = "fatal: Authentication failed for e2e: two";
        assert_eq!(failed.matches(two).count(), 1, "{failed:?}");
        // As often as cargo tries, and not again for a build.
        assert_eq!(p.gate.read("answers"), "one\ntwo\n");
    }
}

/// Started with `&`, giong dev draws no progress: the line it would draw on is
/// the shell's prompt, with what the person types there.
#[test]
fn in_the_background_no_progress_is_drawn() {
    if !toolchain("in_the_background_no_progress_is_drawn") {
        return;
    }
    let p = Project::new("term-bg-progress");
    p.dir.write("build.rs", GATE);
    p.gate.write("closed", "");
    let mut cmd = p.command("sh", &["-c"]);
    cmd.arg(
        "set -m\n\
         \"$E2E_GIONG\" dev &\n\
         until [ -e \"$E2E_GATE/fg\" ]; do sleep 0.05; done\n\
         fg\n",
    )
    .env("E2E_GIONG", GIONG);
    let mut t = Terminal::start(cmd);
    t.wait("building\n");
    // Longer than a build has to last for its progress to be shown. A slow
    // machine makes this a weaker test, never one that fails.
    std::thread::sleep(Duration::from_secs(3));
    let drawn = t.new_text();
    assert!(!drawn.contains("\u{1b}[K"), "{drawn:?}");
    // In the foreground it comes.
    p.gate.write("fg", "");
    t.wait("compiling ");
    std::fs::remove_file(p.gate.join("closed")).unwrap();
    t.wait(HINT);
    t.types("q\n");
    assert_eq!(t.ends(), Some(0));
}

/// git asks for a password on the terminal while cargo fetches a dependency:
/// the question stays there to be read, and the answer is git's.
#[test]
fn a_question_of_git_is_not_drawn_over() {
    if toolchain("a_question_of_git_is_not_drawn_over") {
        asked_by_git("term-git", &["dev"]);
    }
}

/// In the sandbox nothing is fetched: cargo is asked about the project before,
/// and git asks then.
#[cfg(target_os = "linux")]
#[test]
fn a_question_of_git_before_a_build_in_the_sandbox_is_not_drawn_over() {
    let test = "a_question_of_git_before_a_build_in_the_sandbox_is_not_drawn_over";
    if toolchain(test) && crate::build_sandbox::sandbox_here(test) {
        asked_by_git("term-git-sandbox", &["dev", "--sandbox"]);
    }
}

fn asked_by_git(tag: &str, args: &[&str]) {
    let p = Project::new(tag);
    // It asks when the test says so, each time, and reads the answer after a
    // while in which a progress line would have been drawn again.
    p.git_is(
        "until rm \"$E2E_GATE/ask\" 2>/dev/null; do sleep 0.05; done\n\
         printf 'Password for e2e: ' >/dev/tty\n\
         sleep 3\n\
         read -r answer </dev/tty\n\
         echo \"git got $answer\" >/dev/tty\n\
         exit 1;;",
    );
    let mut cmd = p.command(GIONG, args);
    p.with_its_git(&mut cmd);
    let mut t = Terminal::start(cmd);
    t.wait(HINT);
    let manifest = p.dir.read("Cargo.toml");
    p.dir.write(
        "Cargo.toml",
        &format!("{manifest}\n[dependencies]\nsecret = {{ git = \"{SECRET}\" }}\n"),
    );
    let updates = format!("updating git repository `{SECRET}`");
    t.wait(&updates);
    p.gate.write("ask", "");
    // First where it cannot be answered.
    t.wait("Password for e2e: ");
    let again = t.wait(AGAIN);
    assert_eq!(again, format!("\r\u{1b}[K\u{1b}[2m{AGAIN}"));
    t.wait(&updates);
    p.gate.write("ask", "");
    t.wait("Password for e2e: ");
    t.types("hunter2\n");
    let asked = t.wait("git got hunter2\n");
    assert!(!asked.contains('\u{1b}'), "{asked:?}");
    t.wait("nothing serves until ");
}

/// `q` while a new build starts and does not come to serve: nobody waits for
/// `--ready-timeout`, and no failure is told.
#[test]
fn q_ends_a_start_that_does_not_come() {
    if !toolchain("q_ends_a_start_that_does_not_come") {
        return;
    }
    let p = Project::new("term-start");
    let mut t = Terminal::start(p.command(GIONG, &["dev", "--ready-timeout", "3600"]));
    t.wait(HINT);
    p.dir.write(
        "src/main.rs",
        "fn main() {\n    println!(\"up, and never listening\");\n    loop {\n        \
         std::thread::park();\n    }\n}\n",
    );
    t.wait("up, and never listening\n");
    t.types("q\n");
    let said = t.wait("stopping");
    assert!(!said.contains("GIONG-E"), "{said:?}");
    assert_eq!(t.ends(), Some(0));
}
