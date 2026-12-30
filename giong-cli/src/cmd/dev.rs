//! `giong dev`: build the service, run it, and on every save build and
//! restart it, without refusing a request.
//!
//! How a restart refuses nothing (Unix): `giong dev` binds the service's
//! listening sockets itself, once, and starts each build with them open
//! (`GIONG_DEV_LISTEN`), so the service's `TcpListener::bind` shares them and
//! the kernel's queue of connections outlives every build. The new build
//! starts while the old one still serves; when it says it accepts (a byte on
//! `GIONG_DEV_READY`), the old one gets `SIGTERM` and finishes what it was
//! doing within `--grace`.
//!
//! giong dev never serves code older than the files: a build that fails, or
//! a new build that stops before it serves (a panic at start-up, a port it
//! cannot bind, no bind within `--ready-timeout`), stops the old build too
//! and closes the port, so a client is refused at once instead of being
//! answered by old code (or left waiting in a queue nobody takes from). The
//! cause goes to the terminal, the `--json` events and `failure` in
//! `.giong/dev.json`, which `giong dev status` and the dashboard show; the
//! next save builds and starts again. A service that stops by itself later
//! is reported the same way and is not restarted until a save.
//!
//! The addresses come from `--listen`, or `LISTEN` in the environment or in
//! `.env`, or else in `.env.example` (a project fresh from `giong new` has
//! no `.env`). They are read again at each start, so a `LISTEN` changed in
//! `.env` moves the service. Without one, or on a giong older than 1.5, or on
//! Windows, the old build is stopped before the new one starts.
//!
//! In a workspace the service gets the `.env` of the workspace's root and of
//! its own package, whose values win.
//!
//! The files it watches are the project's and those of every package the
//! service is built from that is read from disk (a path dependency outside
//! the project, a `[patch]` with a path): cargo names them in each build
//! ([`Dev::watch_packages`]). So it does with the files a build read, which
//! are watched also where no package is, behind a link or though git ignores
//! them ([`Dev::note_files`]).
//!
//! On a laptop it starts the service with `WORKERS=2` unless `WORKERS` is set
//! (`--prod-like` leaves it to the service). It also sets `RUST_BACKTRACE=1`
//! and a per-process giong-mcp socket (`GIONG_MCP=unix:.giong/mcp-*.sock`, or under /tmp when that path is too long for a socket),
//! unless they are set, and every variable of `.env` the environment does not
//! set already.
//!
//! For other tools it keeps `.giong/dev.json` (what runs, where, the last
//! build) and `.giong/dev.log` (the service's output). With `--json` it prints
//! one JSON object per line for each event, and the service's output goes to
//! the log only.

// A finding is the error of the start-up steps: it goes into the report.
#![allow(clippy::result_large_err)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use giong_json::{json, Value};

use super::echo::Echo;
use super::own::{self, Own};
use super::{devctl, warm, why, Command};
use crate::args::{Args, Flag, Kind};
use crate::build::{self, Terminal};
use crate::buildbox::{self, Stamps, Switch, NO_SANDBOX, SANDBOX};
use crate::code::Code;
use crate::dotenv;
use crate::keys::Keys;
use crate::project::{self, Project};
use crate::report::{Failure, Finding, Report, Severity};
use crate::state;
use crate::store;
use crate::term::{Progress, Screen};
use crate::watch::{self, Change, Watcher, POLL};

pub const COMMAND: Command = Command {
    name: "dev",
    summary: "build and run the service, and restart it on every save without refusing a request",
    usage: "giong dev [--background] [--bin NAME] [--release] [--listen ADDR[,ADDR]] [--lan] \
            [--workers N] [--prod-like] [--once] [--grace S] [--ready-timeout S] \
            [--ui] [--ui-port N] [--warm] [--sandbox | --no-sandbox] [-- service arguments]\n\
            giong dev status [--all]\n\
            giong dev wait [--timeout S]\n\
            giong dev restart [--timeout S]\n\
            giong dev logs [--lines N] [--follow]\n\
            giong dev stop [--all]\n\n\
            One giong dev per project serves it on localhost and rebuilds on every save; there \
            is no other way to run the service while developing (not cargo run, cargo build --release \
            or a container). --background starts it detached from the terminal and returns once \
            it serves, with its address; status says what runs (with --all: on this machine), \
            wait returns once the build of the files as they are now serves or has failed \
            (after an edit: giong dev wait --json, then send requests), \
            restart starts the service again without a build and returns as wait does, \
            logs prints the service's last lines (--follow, -f: and every new one until \
            Ctrl-C or giong dev stops), and stop stops it and what giong started for \
            the project (a database container, its data kept).\n\n\
            Builds the service and runs it; on every save it builds again and swaps the new build \
            in once it accepts connections, so no request is refused. It never serves code older \
            than the files: a build that fails, or a new build that stops before it serves, stops \
            the running one too and closes the port, and giong dev status and the dashboard say \
            why; the next save builds and starts again. A change to .env alone restarts without \
            building, on the new address when LISTEN changed. It watches the project, the \
            path dependencies outside it and every other file that the build read. The \
            service gets the variables of .env (in a \
            workspace the root's, then its own package's), WORKERS=2 (unless set, or \
            --prod-like), RUST_BACKTRACE=1 and a giong-mcp socket. In a terminal a request is \
            one row and keys work: h and Enter lists them. --once builds, runs the service until \
            it exits, and stops. \
            The listening addresses come from --listen or LISTEN (environment, then .env, then \
            .env.example); \
            0.0.0.0 or [::] is served on loopback (127.0.0.1, ::1) unless --lan is given. \
            --ui also serves the dashboard (giong dashboard) on 127.0.0.1:7700 or a port after it. \
            --warm builds what giong check and giong test need in the background, at low \
            priority, once a build serves and nothing changed for a second; a save stops it at \
            once.",
    flags: &[
        Flag {
            name: "bin",
            kind: Kind::Value,
            help: "the binary to run, when the package has several",
        },
        Flag {
            name: "background",
            kind: Kind::Switch,
            help: "start in the background, wait until the service serves, print its address \
                   and return (giong dev status, logs and stop follow it)",
        },
        Flag {
            name: "all",
            kind: Kind::Switch,
            help: "with status or stop: every project where giong dev runs on this machine",
        },
        Flag {
            name: "lines",
            kind: Kind::Value,
            help: "with logs: how many of the last lines to print (default 50)",
        },
        Flag {
            name: "follow",
            kind: Kind::Switch,
            help: "with logs: keep printing new lines until Ctrl-C or giong dev stops (also -f)",
        },
        Flag {
            name: "timeout",
            kind: Kind::Value,
            help: "with wait or restart: the most seconds it waits (default 120)",
        },
        Flag {
            name: "release",
            kind: Kind::Switch,
            help: "build with the release profile",
        },
        Flag {
            name: "listen",
            kind: Kind::Value,
            help: "the addresses the service listens on, such as 127.0.0.1:8080 (comma-separated)",
        },
        Flag {
            name: "lan",
            kind: Kind::Switch,
            help: "let other machines reach the service: keep 0.0.0.0 or [::] in LISTEN \
                   (otherwise giong dev serves those on 127.0.0.1 or ::1)",
        },
        Flag {
            name: "workers",
            kind: Kind::Value,
            help: "WORKERS for the service (default 2 on a laptop)",
        },
        Flag {
            name: "prod-like",
            kind: Kind::Switch,
            help: "leave WORKERS to the service (every core)",
        },
        Flag {
            name: "once",
            kind: Kind::Switch,
            help: "build, run until the service exits, and stop (no watching)",
        },
        Flag {
            name: "grace",
            kind: Kind::Value,
            help: "seconds an old build has to finish after SIGTERM (default 30)",
        },
        Flag {
            name: "ready-timeout",
            kind: Kind::Value,
            help: "seconds a new build has to start accepting (default 30)",
        },
        Flag {
            name: "ui",
            kind: Kind::Switch,
            help: "also serve the dashboard, a local page showing the service (giong dashboard)",
        },
        Flag {
            name: "ui-port",
            kind: Kind::Value,
            help: "the dashboard's port, or the first of ten to try (default 7700; implies --ui)",
        },
        Flag {
            name: "warm",
            kind: Kind::Switch,
            help: "once a build serves and nothing changed for a second, run what giong check and \
                   giong test build first, in the background at low priority, so they find it \
                   done; a save stops it at once (not with --once)",
        },
        SANDBOX,
        NO_SANDBOX,
    ],
    max_words: 1,
    run,
};

/// How many builds and starts in a row may be given up for a newer save
/// before a build runs to its end, so that a file written over and over (by
/// the service, or by the project's own build script) does not keep the
/// service from serving. A start gets more time instead ([`START_MAY_TAKE`]).
const GIVE_UP_AT_MOST: u32 = 2;
/// The longest that is waited for cargo to end after its last word about a
/// build, which takes some 10 ms ([`Dev::note_files`]).
const CARGO_LEAVES: Duration = Duration::from_secs(1);
/// The most watched directories and files one message names.
const MOST_SHOWN: usize = 8;

/// How many alarms of the build sandbox `giong dev status` goes on telling,
/// and how many calls of each.
const ALARMS: usize = 5;
const ALARM_CALLS: usize = 5;
/// How long the project's directory must be missing before the runner takes it
/// as deleted ([`Dev::project_deleted`]).
const DELETED_AFTER: Duration = Duration::from_secs(3);

/// How long a start may take before a save ends it, for the build of that
/// save: one that hangs is not worth `--ready-timeout`, and one that comes up
/// as usual is there before a build could be. Twice as long after each build
/// or start in a row that was given up, for a service that is slow to start
/// and writes a file of the project as it does.
const START_MAY_TAKE: Duration = Duration::from_secs(1);
/// How long a start that is not waited for any more has to end by itself.
const START_LEAVES: Duration = Duration::from_millis(500);
/// How long to wait for a port that the system keeps though no process holds
/// it any more ([`wait_for_ports`]).
const PORT_LET_GO: Duration = Duration::from_secs(2);

/// How long the service of a giong dev that was just stopped has to end by
/// itself before the next one tells it to: past the 250 ms in which giong
/// counts a second signal as the first.
const LEFT_OVER_LEAVES: Duration = Duration::from_secs(1);
/// How many ports after the project's own a linked git worktree looks at for
/// a free one: more worktrees than that are hardly served at once.
const OTHER_PORTS: u16 = 50;
/// How long a new build must stay up after it binds, when not all of its
/// listeners say that they accept, before it counts as started and the
/// running one is retired: a build that binds and then fails in its start-up
/// is a failed start (#431). The running one stops taking new connections at
/// the bind already, so no client waits for this.
#[cfg_attr(not(unix), allow(dead_code))] // the shared-socket path is Unix only
const SETTLE_AFTER_READY: Duration = Duration::from_millis(200);
/// How long after the last sign from its listeners a new build counts as
/// started once each of them is asked for connections (giong says so): what a
/// worker does before it accepts, the start-up that may fail, is then behind
/// it. Time for the other workers to bind.
#[cfg_attr(not(unix), allow(dead_code))]
const SETTLE_ACCEPTING: Duration = Duration::from_millis(30);
/// How long a program without an address must run before it counts as
/// started: a program that fails in its start-up is a failed start. The
/// time counts from the first sign that its own code runs (a line of
/// output, or its MCP socket), not from the spawn: a system that checks a
/// new program before its first run holds it back before `main` (#908).
const ALIVE_AFTER_MAIN: Duration = Duration::from_millis(300);
/// How long after the spawn a program without an address is waited for to
/// show that its code runs, before it counts as started for being alive.
/// macOS checks a new program before it runs (each build is one, since
/// cargo writes it as a new file there): its `main` began 282 to 298 ms
/// after the spawn on an iMac, and up to 700 ms with a test suite running
/// (#908). Elsewhere a program that says nothing counts as before, alive
/// [`ALIVE_AFTER_MAIN`] after its spawn.
const MAIN_WAIT: Duration = if cfg!(target_os = "macos") {
    Duration::from_secs(2)
} else {
    ALIVE_AFTER_MAIN
};
/// The file in `.giong/` by which `giong dev wait` asks the runner to look
/// at the files now ([`Dev::wait_asked`]).
pub(crate) const WAIT_FILE: &str = "wait";
/// The file in `.giong/` by which `giong dev stop` asks the runner to stop
/// ([`Dev::stop_asked`]).
pub(crate) const STOP_FILE: &str = "stop";
/// The file in `.giong/` by which `giong dev restart`, and `giong db` for the
/// database it changed, ask the runner to start the service again
/// ([`devctl::ask_restart`]). It holds who asks.
pub(crate) const RESTART_FILE: &str = "restart";
/// The file in `.giong/` by which `giong db reset` has the runner stop the
/// service, which holds the SQLite file, for as long as the file is there
/// ([`devctl::ask_let_go`]). It names the process that asks.
pub(crate) const LET_GO_FILE: &str = "let-go";
/// How long the service stays stopped for a `giong db reset` that does not end:
/// one that Ctrl-Z stopped, say.
const LET_GO_AT_MOST: Duration = Duration::from_secs(120);
/// The file in `.giong/` by which a command that finds the runner in the list
/// of running ones, but no `dev.json`, asks for it
/// ([`devctl::ask_for_state`]).
pub(crate) const STATE_FILE: &str = "state";
/// What [`RESTART_FILE`] holds when `giong dev restart` asks.
pub(crate) const RESTART_WORD: &str = "giong dev restart";
/// The last lines of a service's output kept for a report, once its
/// backtraces are cut to the project's own frames ([`trim_backtraces`]).
const TAIL: usize = 40;
/// The last lines kept to make those of: a panic's backtrace alone can be
/// a hundred lines, and its message comes before them.
const TAIL_RAW: usize = 400;
/// How much of a line of the service's output is read at once: the log gets
/// all of a longer one, in pieces, but nothing here holds it whole.
const LINE_READ: usize = 1 << 20;
/// How much of a line is kept with the last lines.
const LINE_KEPT: usize = 16 << 10;

fn run(args: &Args) -> Result<Report, Failure> {
    match args.words.first().map(String::as_str) {
        Some("status") => return devctl::status(args),
        Some("wait") => return devctl::wait(args),
        Some("restart") => return devctl::restart(args),
        Some("logs") => return devctl::logs(args),
        Some("stop") => return devctl::stop(args),
        Some(word) => return Err(devctl::unknown_word(word)),
        None => {}
    }
    if args.has("all")
        || args.has("follow")
        || args.value("lines").is_some()
        || args.value("timeout").is_some()
    {
        return Err(Failure::new(
            Code::USAGE,
            "--all, --lines, --follow and --timeout go with a word: giong dev status --all, giong \
             dev stop --all, giong dev logs --lines N --follow, giong dev wait --timeout S, giong \
             dev restart --timeout S",
            "add the word",
        ));
    }
    if args.has("background") {
        let argv: Vec<String> = std::env::args().skip(1).collect();
        return devctl::background(args, &argv);
    }
    let project = devctl::project_here()?;
    let mut dev = Dev::new(project, args)?;
    let result = dev.serve();
    dev.shutdown();
    result
}

/// Where a build is.
#[derive(Clone, Debug, Default)]
struct BuildState {
    state: &'static str,
    started_at: u64,
    finished_at: Option<u64>,
    took_ms: Option<u64>,
    errors: usize,
    warnings: usize,
    error: Option<String>,
    /// The first errors by code, title and place, for `failure.errors`.
    first_errors: Vec<Value>,
}

/// A thread that copies one stream of the service's output ([`Dev::tee`]).
struct Reader {
    thread: std::thread::JoinHandle<()>,
    /// Whether it is at work on what it read last, and not waiting for more.
    busy: Arc<AtomicBool>,
}

impl Reader {
    fn of<R: Read + Send + 'static>(
        stream: R,
        copy: impl FnOnce(BufReader<Told<R>>) + Send + 'static,
    ) -> Reader {
        let busy = Arc::new(AtomicBool::new(false));
        let stream = BufReader::new(Told {
            stream,
            busy: Arc::clone(&busy),
        });
        Reader {
            thread: std::thread::spawn(move || copy(stream)),
            busy,
        }
    }
}

/// A stream that tells when its reader comes for more ([`Reader::busy`]).
struct Told<R> {
    stream: R,
    busy: Arc<AtomicBool>,
}

impl<R: Read> Read for Told<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.busy.store(false, Ordering::Relaxed);
        let read = self.stream.read(buf);
        self.busy.store(true, Ordering::Relaxed);
        read
    }
}

/// A running build of the service.
struct Service {
    child: Child,
    pid: u32,
    mcp: PathBuf,
    /// Its last lines, each with whether it came on stderr.
    tail: Arc<Mutex<VecDeque<(String, bool)>>>,
    /// The threads copying its output ([`Dev::tee`]): they end when its
    /// output closes, so a report waits for them to have its last lines.
    readers: Vec<Reader>,
    /// giong dev's end of the ready channel: `\n` comes for each bind of a
    /// handed-down socket, `s` asks to stop accepting, `d` answers it.
    #[cfg(unix)]
    ready: Option<std::os::unix::net::UnixStream>,
    /// The `\n` bytes read so far.
    #[cfg(unix)]
    binds: usize,
    /// It was asked to stop accepting ([`Dev::stop_accepting`]).
    #[cfg(unix)]
    stopped_accepting: bool,
    /// When it started ([`started`]): with the pid, names this process in
    /// `dev.json` even after the pid is reused.
    started: Option<String>,
    /// Its main thread panicked (its output said so): the process is on its
    /// way out, so it has not started, however long it stays up while the
    /// panic hook prints a backtrace. Cleared when it first accepts or binds:
    /// a panic it caught before that did not end it. A process still up at
    /// --ready-timeout after one caught it too.
    main_panicked: Arc<AtomicBool>,
    /// It wrote a line of output: its own code runs, so it is past the
    /// check a system makes of a new program before its first run.
    spoke: Arc<AtomicBool>,
    /// The file it was started from (on Windows a copy of cargo's).
    #[cfg_attr(target_os = "linux", allow(dead_code))] // Linux reads /proc/<pid>/exe
    program: PathBuf,
    /// What its binary holds, once it serves: a build that comes out the
    /// same leaves it serving ([`Dev::same_build_serves`]).
    fingerprint: Option<Fingerprint>,
}

/// Why nothing serves: the last change did not build or start, or the
/// service stopped by itself. Cleared when a build serves again.
struct Failed {
    /// `build`, `start` or `exited`.
    stage: &'static str,
    finding: Finding,
    /// The compiler's first errors, when the build failed.
    errors: Vec<Value>,
    at: u64,
    /// The build that served until then, stopped because of it.
    stopped: Option<u32>,
}

impl Failed {
    fn to_json(&self) -> Value {
        let mut v = self.finding.to_json();
        v["stage"] = json!(self.stage);
        v["at"] = json!(self.at);
        v["stopped_pid"] = json!(self.stopped);
        v["errors"] = json!(self.errors);
        v
    }
}

/// An old build finishing its requests.
struct Retiring {
    child: Child,
    /// As in [`Service`]: they name it in `dev.json`.
    started: Option<String>,
    program: PathBuf,
    kill_at: Instant,
    /// When it was asked to end ([`Own::asked_to_end`]).
    asked: SystemTime,
    /// Nothing took its place ([`Dev::stop_serving`]): it is left to finish
    /// its requests, though the port stays open until it ends.
    stopped: bool,
}

struct Dev {
    project: Project,
    json: bool,
    /// Where it writes for people, when not with `--json`.
    screen: Arc<Screen>,
    /// The keys a person can use, once the first build is over.
    keys: Option<Keys>,
    package: String,
    bin: String,
    /// The directory of the package that has the binary.
    package_dir: PathBuf,
    /// Whose `.env` and `.env.example` the service gets ([`dotenv::folders`]).
    settings: Vec<PathBuf>,
    /// The packages the service is built from that are read from disk, by
    /// directory, as the last build named them ([`Dev::note_packages`]).
    local: BTreeSet<PathBuf>,
    /// The files that the last build which came to its end read from disk
    /// ([`Dev::note_files`]), and cargo's list of them.
    read: BTreeSet<PathBuf>,
    read_list: String,
    /// The list of the last build was not looked at yet.
    read_due: bool,
    /// One of the two, or a Cargo.toml, changed, and the watcher was not
    /// told yet.
    local_changed: bool,
    /// The files by which rustup chose the toolchain of the last build
    /// ([`Dev::decide_again`]).
    toolchain: Stamps,
    /// The `.env` files of `settings` that are links, as the service and the
    /// watcher know them ([`Dev::follow_links`]).
    links: Vec<PathBuf>,
    /// When the last build began, by the clock of the file system.
    build_began: SystemTime,
    /// What changed last is only what the build before made, and was there
    /// when the service started ([`Dev::changed`]).
    found: bool,
    release: bool,
    service_args: Vec<String>,
    workers: Option<String>,
    /// The `WORKERS` the service gets, as of the last start; `None`: its own
    /// choice.
    given_workers: Option<String>,
    prod_like: bool,
    once: bool,
    grace: Duration,
    #[cfg_attr(not(unix), allow(dead_code))] // the shared-socket path is Unix only
    ready_timeout: Duration,
    /// The dashboard's port, with --ui or --ui-port.
    ui: Option<u16>,
    /// `--listen` as given, and `--lan`: what [`address`] reads besides the
    /// environment and the settings.
    listen_flag: Option<String>,
    lan: bool,
    /// The addresses whose sockets the service is handed; empty when it
    /// binds by itself.
    listen: Vec<SocketAddr>,
    /// The addresses the service is told to listen on (`LISTEN`), after
    /// [`loopback_unless_lan`]; empty: the service's own choice.
    addresses: Vec<SocketAddr>,
    /// The ones the settings name ([`address`]).
    wanted: Vec<SocketAddr>,
    /// The addresses last told: the project's files name them, or a note did
    /// ([`Dev::say_other_ports`]).
    told: Vec<SocketAddr>,
    /// How many ports after one in use may be taken instead of it:
    /// [`OTHER_PORTS`] in a linked git worktree whose address comes from the
    /// files, which name the same one in every worktree; else none.
    other_ports: u16,
    #[cfg(unix)]
    listeners: Vec<std::os::fd::OwnedFd>,
    /// The listening sockets while nothing serves, where the port cannot be
    /// closed because the build that served holds them too until it ends:
    /// the next start hands them on, and does not wait for that build.
    #[cfg(unix)]
    closing: Vec<std::os::fd::OwnedFd>,
    exe: Option<PathBuf>,
    log_path: PathBuf,
    log: Arc<Mutex<DevLog>>,
    current: Option<Service>,
    retiring: Vec<Retiring>,
    /// Builds that served after an earlier start: one that served, or one
    /// that failed (a service that started once its `.env` was right).
    restarts: u64,
    /// A build has started once.
    served: bool,
    /// Every start attempted: names each service's giong-mcp socket, so a new
    /// build never takes the socket of the one still serving.
    starts: u64,
    started_at: u64,
    build: BuildState,
    /// Why nothing serves, when nothing does because of a failure.
    failure: Option<Failed>,
    /// What the build sandbox refused since this giong dev began that no
    /// build needs: the next save may serve a moment later, and a script that
    /// asks only once is quiet then.
    alarms: Vec<Finding>,
    /// And those of the last build, which its failure tells.
    last_alarms: Vec<Finding>,
    /// A build is being started (until it serves or fails). `dev.json` says
    /// so of a start that is wanted too ([`Dev::restart_wanted`]).
    starting: bool,
    /// The services' last panics and `5xx` answers, read from their output
    /// by [`Dev::tee`].
    recent_errors: Arc<Mutex<RecentErrors>>,
    /// The pid of the last build that was started, whether or not it served:
    /// its errors tell why when nothing serves.
    newest: Option<u32>,
    /// The first warnings of the last build (code, title, place).
    warnings: Vec<Value>,
    /// When the last look at the files that `giong dev wait` asked for
    /// began (Unix ms), written once what it found was built and served or
    /// failed: a waiter that asked before then has its answer.
    synced_at: Option<u64>,
    /// The service is to start again, and has not since ([`Dev::restart_asked`]).
    restart_wanted: bool,
    /// When a request to start the service again was last taken: at that
    /// start, or at the build it needed that failed. Written with a state
    /// that says so, so whoever asked before then finds the outcome of its
    /// request once `starting` and `building` are over.
    restart_taken_at: Option<u64>,
    report: Report,
    /// `--background` started this runner (its events go to
    /// `.giong/runner.log`, and it has a process group of its own).
    background: bool,
    /// The build store's pass over the last build (src/store.rs), running
    /// beside the service; stopped before the next build.
    store_pass: Option<(std::thread::JoinHandle<()>, Arc<AtomicBool>)>,
    /// The cargo of the last build, while it exits ([`build::Outcome`]).
    cargo_leaving: Option<std::thread::JoinHandle<()>>,
    /// The Cargo.lock the dev build was last filled for (src/store.rs,
    /// `fill`): filled again only when the dependencies change.
    filled_for: Option<Vec<u8>>,
    /// Cargo keeps no `Cargo.lock` at the root of the workspace
    /// (`resolver.lockfile-path`): it is not asked for one again.
    lock_elsewhere: bool,
    /// `--warm`: the builds of giong check and giong test, run ahead
    /// (src/cmd/warm.rs). Not with `--once`, which watches nothing.
    warm: Option<warm::Warm>,
    /// Since when the project's directory is missing ([`Dev::project_deleted`]).
    missing_since: Option<Instant>,
    /// What changed and has no build yet: a newer save gave its build up.
    /// Or it waits for such a save ([`Dev::pause`]).
    unbuilt: Vec<PathBuf>,
    /// When the last start began, by the system's clock.
    start_began: SystemTime,
    /// What the project writes itself.
    own: Own,
    /// What changed last may be so: until when it waits for another save, and
    /// the state of the last build until then.
    pause: Option<(Instant, &'static str)>,
    /// How many builds and starts in a row were given up for a newer save
    /// ([`GIVE_UP_AT_MOST`]).
    given_up: u32,
    /// The dependencies are built, as far as this runner knows: what is left
    /// to build is the project's own code.
    deps_built: bool,
    /// What `giong db up` left in `.giong`, as of `kept_at`.
    kept: crate::procs::Kept,
    kept_at: Instant,
    /// Whether the builds are in the build sandbox.
    sandbox: Sandbox,
}

/// The switch of the build sandbox ([`Switch`]), decided again when a
/// `Cargo.toml` changes that can change it while `giong dev` runs.
struct Sandbox {
    switch: Switch,
    /// The command line, for its flags.
    args: Args,
    /// What `switch` was read from.
    from: Stamps,
    /// What the person was told last.
    said: Option<Switch>,
}

impl Sandbox {
    fn of(args: &Args, project: &Project) -> Result<Sandbox, Failure> {
        let from = Stamps::of(Sandbox::places(project, project));
        // `project` was read before that: a line saved in between would
        // change no stamp.
        let of = |p: &Project| Switch::of(args, p, &[]);
        let switch = of(project)?.look_again(project, &[], of)?;
        let sandbox = Sandbox {
            switch,
            args: args.clone(),
            from,
            said: None,
        };
        sandbox.goes_with_warm()?;
        Ok(sandbox)
    }

    /// Every `Cargo.toml` that has a say, there or not: those above the
    /// directory of `project`, where giong dev builds and cargo looks for
    /// the root of a workspace, and those of the workspace that it is in
    /// `now`.
    fn places(project: &Project, now: &Project) -> Vec<PathBuf> {
        let above = project.root.ancestors().map(Path::to_path_buf);
        let members = now.packages().filter_map(|p| p["manifest_path"].as_str());
        above
            .chain([now.root.clone()])
            .map(|d| d.join("Cargo.toml"))
            .chain(members.map(PathBuf::from))
            .collect()
    }

    /// The warm builds are not in the sandbox.
    fn goes_with_warm(&self) -> Result<(), Failure> {
        if self.args.has("warm") && !self.args.has("once") {
            self.switch
                .not_in_it("giong dev --warm", "leave out --warm")?;
        }
        Ok(())
    }

    /// Before a build: every `Cargo.toml` that has a say, as they are before
    /// cargo reads them, when it has to be asked again for the project's line.
    fn asks_again(&self, project: &Project) -> Option<Stamps> {
        (self.switch.is_the_projects() && self.from.changed())
            .then(|| Stamps::of(Sandbox::places(project, project)))
    }

    /// Decides before each build, by what cargo said of the project after
    /// [`Sandbox::asks_again`] when that has it `asked`.
    /// A `Cargo.toml` that it cannot read is an error here, and not left to
    /// the build: by then somebody may have saved a whole one, with a line.
    /// But where nobody ever spoke of the sandbox it is the build's failure,
    /// as without one.
    fn decide(
        &mut self,
        project: &Project,
        asked: Option<(Stamps, Result<Project, Failure>)>,
    ) -> Result<(), Failure> {
        match asked {
            None => {}
            Some((mut from, Ok(now))) => {
                from.add(Sandbox::places(project, &now));
                self.switch = Switch::of(&self.args, &now, &[])?;
                self.from = from;
            }
            Some((from, Err(_))) if !self.switch.is_said(from.paths()) => {}
            Some((_, Err(f))) => return Err(f),
        }
        self.goes_with_warm()
    }

    /// The files by which rustup chooses the toolchain of `project`.
    fn toolchains(project: &Project) -> Vec<PathBuf> {
        let names = ["rust-toolchain.toml", "rust-toolchain"];
        let above = project.root.ancestors();
        above.flat_map(|d| names.map(|name| d.join(name))).collect()
    }

    /// What to say as a build starts: notes, and the word for the build. It
    /// names the sandbox with the first build and when that changes, not
    /// with each save.
    fn news(&mut self) -> (Vec<String>, &'static str) {
        if self.said.as_ref() == Some(&self.switch) {
            return (Vec::new(), "building");
        }
        let before = self.said.replace(self.switch.clone());
        let word = match (self.switch.is_on(), before.is_some_and(|b| b.is_on())) {
            (true, _) => "building in the sandbox",
            (false, true) => "building without the sandbox",
            (false, false) => "building",
        };
        (self.switch.notes().to_vec(), word)
    }
}

/// What became of a build ([`Dev::build_once`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Built {
    Yes,
    Failed,
    /// Files were saved while it ran: what it made is older than they are. Or
    /// `giong dev stop` or the key `q` ended it, or came before it.
    GivenUp,
}

/// What a cargo that ran for a build, or in its place, came to.
type Ran = Result<build::Outcome, Failure>;

/// What became of a build after which files were saved: it is one that was given
/// up, and what it says of the files before is not told, also not that cargo
/// could not read a manifest. But what the sandbox refused is.
fn of_older_files(ran: Ran) -> Ran {
    match ran {
        Ok(mut o) if o.alarms.is_empty() => {
            o.given_up = true;
            Ok(o)
        }
        Err(f) if f.code != Code::BUILD_REFUSED => Ok(build::Outcome::ended()),
        told => told,
    }
}

/// Why no service came of a start ([`Dev::start`]).
enum NotStarted {
    Failed(Finding),
    /// A file was saved, or `giong dev stop` asked, while it was waited for.
    GivenUp,
}

impl From<Finding> for NotStarted {
    fn from(finding: Finding) -> NotStarted {
        NotStarted::Failed(finding)
    }
}

/// How large `.giong/dev.log` grows before its older part moves to
/// `dev.log.1` (replacing the one before): a service under load writes
/// tens of MB a minute, and `giong dev logs`, `giong record` and the
/// dashboard read the file.
const LOG_CAP: u64 = 16 << 20;

/// `.giong/dev.log`: the services' output, its last [`LOG_CAP`] bytes and
/// up to as many before them in `dev.log.1`.
struct DevLog {
    file: File,
    path: PathBuf,
    written: u64,
    cap: u64,
}

impl DevLog {
    /// A new log for this session (the last session's is removed).
    fn create(path: &Path, cap: u64) -> std::io::Result<DevLog> {
        let _ = fs::remove_file(rotated(path));
        Ok(DevLog {
            file: state::create(path)?,
            path: path.to_path_buf(),
            written: 0,
            cap,
        })
    }

    fn write_line(&mut self, line: &[u8]) {
        if self.written >= self.cap {
            // Moved aside whole, then a new file: a reader that holds the
            // old one reads it to its end. Where the move fails, the file
            // starts again empty.
            let _ = fs::rename(&self.path, rotated(&self.path));
            self.start_again();
        }
        if self.file.write_all(line).is_ok() {
            self.written += line.len() as u64;
        }
    }

    /// Goes on in a new file when somebody deleted this one.
    fn put_back(&mut self) {
        if !state::exists(&self.path) {
            self.start_again();
        }
    }

    /// Goes on in a new file. Not writable now: stop counting until it is.
    fn start_again(&mut self) {
        if let Ok(file) = state::create(&self.path) {
            self.file = file;
        }
        self.written = 0;
    }
}

/// Where the older part of a log goes: `dev.log.1`.
pub(crate) fn rotated(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".1");
    path.with_file_name(name)
}

/// "shop", or "shop and 2 other projects".
pub fn sources(from: &[PathBuf]) -> String {
    let name = |p: &PathBuf| {
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.display().to_string())
    };
    match from {
        [] => "other projects".into(),
        [one] => name(one),
        [first, rest @ ..] => format!(
            "{} and {} other project{}",
            name(first),
            rest.len(),
            if rest.len() == 1 { "" } else { "s" }
        ),
    }
}

/// One pass of the build store over `profile`, and its hourly gc: says
/// what it saved, and nothing when it saved nothing or could not run
/// (`giong cache` tells why). Without a `screen` it says so in JSON.
fn store_pass(
    profile: &Path,
    build_dir: &Path,
    root: &Path,
    screen: Option<&Screen>,
    cancel: &AtomicBool,
) {
    let Ok(store) = store::Store::open() else {
        return;
    };
    let Some(local) = store::local_packages(root) else {
        return;
    };
    let Ok(pass) = store::share(&store, profile, &local, cancel) else {
        return;
    };
    let _ = store::note_built(&store, build_dir, root);
    let say = |message: String, fields: Value| {
        if let Some(screen) = screen {
            screen.say("store", false, &message);
        } else {
            let mut doc = json!({"event": "store", "message": message, "time": unix_ms()});
            if let (Some(d), Value::Object(f)) = (doc.as_object_mut(), fields) {
                d.extend(f);
            }
            let _ = writeln!(std::io::stdout().lock(), "{doc}");
        }
    };
    if pass.linked_bytes > 0 {
        say(
            format!(
                "{} of dependency builds now shared with your other projects (giong cache)",
                super::clean::human(pass.linked_bytes)
            ),
            json!({"linked_files": pass.linked_files, "linked_bytes": pass.linked_bytes}),
        );
    }
    let due =
        store::now().saturating_sub(store::registry(&store).last_gc) >= store::GC_EVERY.as_secs();
    if due && !cancel.load(Ordering::Relaxed) {
        let g = store::gc(
            &store,
            store::budget_from_env(),
            Some(build_dir),
            false,
            cancel,
        );
        let trimmed: u64 = g.trimmed.iter().map(|t| t.1).sum();
        if g.unused_bytes + trimmed > 0 {
            say(
                format!(
                    "freed {} of builds no project uses, or over the budget (giong cache)",
                    super::clean::human(g.unused_bytes + trimmed)
                ),
                json!({"unused_bytes": g.unused_bytes, "trimmed_bytes": trimmed}),
            );
        }
    }
}

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn secs(args: &Args, name: &str, default: u64) -> Result<Duration, Failure> {
    Ok(Duration::from_secs(
        args.number::<u64>(name)?.unwrap_or(default).min(3600),
    ))
}

impl Dev {
    fn new(project: Project, args: &Args) -> Result<Dev, Failure> {
        let state_dir = state::ensure(&project.root).map_err(|e| {
            Failure::new(
                Code::USAGE,
                format!(
                    "{} cannot be used: {e}",
                    state::dir(&project.root).display()
                ),
                "check that the project directory is writable and that .giong is a folder of \
                 its own, not a link",
            )
        })?;
        let (left_over, was_on) = refuse_if_running(&project)?;
        let (package, bin, package_dir) = pick_binary(&project, args.value("bin"))?;
        let workers = match args.number::<u32>("workers")? {
            Some(0) => {
                return Err(Failure::new(
                    Code::USAGE,
                    "--workers 0 runs nothing",
                    "give 1 or more",
                ))
            }
            n => n.map(|n| n.to_string()),
        };
        let settings = dotenv::folders(&project.root, &package_dir);
        let (listen_flag, lan) = (args.value("listen").map(String::from), args.has("lan"));
        let address = address(listen_flag.as_deref(), lan, args.has("once"), &settings)?;
        let sandbox = Sandbox::of(args, &project)?;
        let log_path = state_dir.join("dev.log");
        let log = DevLog::create(&log_path, LOG_CAP).map_err(|e| {
            Failure::new(
                Code::USAGE,
                format!("{} cannot be written: {e}", log_path.display()),
                "check that the project directory is writable and that .giong/dev.log is not a \
                 link",
            )
        })?;
        let mut dev = Dev {
            json: args.json(),
            screen: Arc::new(Screen::new(args.json())),
            keys: None,
            package,
            bin,
            package_dir,
            settings,
            local: BTreeSet::new(),
            read: BTreeSet::new(),
            read_list: String::new(),
            read_due: false,
            start_began: SystemTime::UNIX_EPOCH,
            own: Own::default(),
            pause: None,
            local_changed: true,
            toolchain: Stamps::of(Sandbox::toolchains(&project)),
            links: Vec::new(),
            build_began: SystemTime::now(),
            found: false,
            release: args.has("release"),
            service_args: args.rest.clone(),
            given_workers: workers.clone(),
            workers,
            prod_like: args.has("prod-like"),
            once: args.has("once"),
            grace: secs(args, "grace", 30)?,
            ready_timeout: secs(args, "ready-timeout", 30)?,
            ui: match args.number::<u16>("ui-port")? {
                Some(port) => Some(port),
                None => args.has("ui").then_some(crate::dashboard::PORT),
            },
            listen_flag,
            lan,
            listen: Vec::new(),
            addresses: Vec::new(),
            wanted: Vec::new(),
            told: Vec::new(),
            other_ports: 0,
            #[cfg(unix)]
            listeners: Vec::new(),
            #[cfg(unix)]
            closing: Vec::new(),
            exe: None,
            log_path,
            log: Arc::new(Mutex::new(log)),
            current: None,
            retiring: Vec::new(),
            restarts: 0,
            starts: 0,
            served: false,
            started_at: unix_ms(),
            build: BuildState::default(),
            failure: None,
            alarms: Vec::new(),
            last_alarms: Vec::new(),
            starting: false,
            synced_at: None,
            restart_wanted: false,
            restart_taken_at: None,
            recent_errors: Arc::new(Mutex::new(RecentErrors::default())),
            newest: None,
            warnings: Vec::new(),
            report: Report::new("dev"),
            background: std::env::var_os(devctl::BACKGROUND_VAR).is_some_and(|v| v == "1"),
            store_pass: None,
            cargo_leaving: None,
            filled_for: None,
            lock_elsewhere: false,
            warm: (args.has("warm") && !args.has("once"))
                .then(|| warm::Warm::new(&project.root, project.settings_here())),
            missing_since: None,
            unbuilt: Vec::new(),
            given_up: 0,
            deps_built: false,
            kept: crate::procs::Kept::default(),
            kept_at: Instant::now(),
            sandbox,
            project,
        };
        // A stop or a restart asked of a runner that had already gone, and a
        // warm build asked to make way.
        let _ = fs::remove_file(state_dir.join(STOP_FILE));
        let _ = fs::remove_file(state_dir.join(RESTART_FILE));
        let _ = fs::remove_file(state_dir.join(LET_GO_FILE));
        let _ = fs::remove_file(state_dir.join(warm::YIELD_FILE));
        if !left_over.is_empty() {
            dev.finish_left_over(&left_over);
        }
        wait_for_ports(&was_on, PORT_LET_GO);
        dev.set_address(address);
        #[cfg(unix)]
        dev.bind()?;
        Ok(dev)
    }

    /// Takes `address` as where the service listens, and says what there is
    /// to say about it. The sockets of the one before are closed; the new
    /// ones are bound by [`Dev::bind`].
    fn set_address(&mut self, address: Address) {
        #[cfg(unix)]
        {
            self.listeners.clear();
            self.closing.clear();
        }
        self.listen.clear();
        // Said once, not again when the address moves.
        let first = self.addresses.is_empty();
        if let Some(note) = address.note {
            self.say("note", note, json!({}));
        }
        let from_files = self.listen_flag.is_none() && !address.listen.is_empty();
        self.other_ports = if from_files && may_take_another_port(&self.project.root) {
            OTHER_PORTS
        } else {
            0
        };
        self.addresses.clone_from(&address.listen);
        self.told.clone_from(&address.listen);
        self.wanted = address.listen;
        for finding in address.network {
            self.say(
                "warning",
                finding.title.clone(),
                json!({"code": finding.code.to_string(), "detail": finding.detail, "fix": finding.fix}),
            );
            self.report.push(finding);
        }
        if self.addresses.is_empty() {
            if !self.once {
                self.say(
                    "note",
                    "no LISTEN address (in --listen, the environment, .env or .env.example): each \
                     restart stops the old build first, so connections are refused for a moment"
                        .into(),
                    json!({}),
                );
            }
            return;
        }
        #[cfg(unix)]
        if giong_takes_sockets(&self.project) {
            self.listen = self.addresses.clone();
            return;
        }
        if first {
            let why = if cfg!(unix) {
                "this project's giong is older than 1.5, which cannot share giong dev's sockets: \
                 each restart stops the old build first"
            } else {
                "on Windows each restart stops the old build first"
            };
            self.say("note", why.into(), json!({}));
        }
        self.look_for_ports(&self.addresses.clone(), &[]);
    }

    /// Where the service binds by itself: serves `wanted`, each on the next
    /// free port when its own is in use, as the `refused` ones are whatever a
    /// look finds. False when there is none it may take. The ports are only
    /// looked at, so another program may still be first
    /// ([`Dev::start_where_free`]).
    fn look_for_ports(&mut self, wanted: &[SocketAddr], refused: &[SocketAddr]) -> bool {
        if self.other_ports == 0 {
            return false;
        }
        let free = on_free_ports(wanted, self.other_ports, |a| {
            if refused.contains(&a) {
                return Err(std::io::ErrorKind::AddrInUse.into());
            }
            look_at(a)
        });
        if let Ok(free) = &free {
            self.addresses = free.iter().map(|(a, ())| *a).collect();
        }
        free.is_ok()
    }

    /// Starts a service that binds by itself, and again on the next free port
    /// when its own bind is refused, if it may have another. The refusal
    /// counts, not a look afterwards: the program that had the port may have
    /// ended since. But a service refused twice in a row where nobody is
    /// found wants a port that is not among its addresses: they stay, and the
    /// next start is on them.
    fn start_where_free(
        &mut self,
        exe: &Path,
        mut watcher: Option<&mut Watcher>,
    ) -> Result<Service, NotStarted> {
        let wanted = self.addresses.clone();
        let mut refused = Vec::new();
        let mut nobody_there = false;
        loop {
            let started = self.start(exe, false, watcher.as_deref_mut());
            if !matches!(&started, Err(NotStarted::Failed(f)) if f.code == Code::PORT_IN_USE) {
                return started;
            }
            let mut used = self.addresses.clone();
            used.retain(|a| look_at(*a).is_err());
            let nobody_twice = nobody_there && used.is_empty();
            nobody_there = used.is_empty();
            if nobody_there {
                used.clone_from(&self.addresses);
            }
            refused.extend(used);
            if nobody_twice || !self.look_for_ports(&wanted, &refused) {
                self.addresses = wanted;
                return started;
            }
        }
    }

    /// Where a browser reaches the service, for the keys.
    fn address_to_open(&self) -> Option<SocketAddr> {
        self.addresses.first().map(|a| probe_address(*a))
    }

    /// Says which other ports are served than those told so far, once they
    /// are held: by this runner's sockets, or by the service that binds them.
    /// The keys open the page there.
    fn say_other_ports(&mut self) {
        if let Some(keys) = &self.keys {
            keys.serves_on(self.address_to_open());
        }
        let told = std::mem::replace(&mut self.told, self.addresses.clone());
        for (addr, other) in told
            .iter()
            .zip(&self.addresses)
            .filter(|(told, now)| told != now)
        {
            let holder = devctl::port_project(addr.port())
                .map(|root| format!(" (giong dev of {})", root.display()))
                .unwrap_or_default();
            self.say(
                "note",
                format!(
                    "{addr} is in use{holder}: this git worktree is served on {other} \
                     (--listen or LISTEN names another)"
                ),
                json!({"wanted": addr.to_string(), "listen": other.to_string()}),
            );
        }
    }

    /// Waits for the services of the runner before this one: the build that
    /// served, and those stopped before it that were still at a request. A
    /// runner ends at once at Ctrl-C, a service after the requests it has:
    /// started again right away, giong dev found the port in use, by the very
    /// service it had just stopped.
    fn finish_left_over(&mut self, services: &[LeftOver]) {
        for service in services {
            self.say(
                "note",
                format!(
                    "the service of the last giong dev (pid {}) is still finishing: waiting for it",
                    service.pid
                ),
                json!({"pid": service.pid}),
            );
        }
        let still = |limit: Duration| {
            let until = Instant::now() + limit;
            let mut left: Vec<&LeftOver> = services.iter().collect();
            left.retain(|s| !s.gone_by(until));
            left
        };
        // Nobody may have told it (its runner was killed), or a request
        // keeps it: a giong service then ends at this second signal.
        let left = still(LEFT_OVER_LEAVES);
        if !left.is_empty() {
            left.iter().for_each(|s| end_process(s.pid, false));
            let left = still(self.grace);
            if !left.is_empty() {
                left.iter().for_each(|s| end_process(s.pid, true));
                still(LEFT_OVER_LEAVES);
            }
        }
        // A process that ends is gone, as macOS tells it, a moment before the
        // port it held is free. Only that one is waited for: in a git worktree
        // the port that the files name may be another giong dev's for good.
        let until = Instant::now() + LEFT_OVER_LEAVES;
        let held = || services.iter().flat_map(|s| &s.addresses);
        while held().any(|a| in_use(*a)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Binds the listening sockets the service will share, unless they are
    /// open: they are closed while nothing can serve, or could not be
    /// ([`Dev::stop_serving`]). The one that finds a port free is the one that
    /// serves: a port let go again could be another giong dev's a moment later.
    #[cfg(unix)]
    fn bind(&mut self) -> Result<(), Failure> {
        if self.listeners.is_empty() {
            self.listeners = std::mem::take(&mut self.closing);
        }
        if self.listeners.is_empty() && !self.listen.is_empty() {
            let bound = on_free_ports(&self.listen, self.other_ports, crate::devsock::listen_on)
                .map_err(|(addr, e)| cannot_bind(addr, &e))?;
            (self.listen, self.listeners) = bound.into_iter().unzip();
            self.addresses.clone_from(&self.listen);
            self.say_other_ports();
        }
        Ok(())
    }

    /// Where the service listens by the settings as they are now.
    fn address_now(&self) -> Result<Address, Failure> {
        address(
            self.listen_flag.as_deref(),
            self.lan,
            self.once,
            &self.settings,
        )
    }

    /// Reads the settings again before a start: with another address in
    /// them, what served is stopped and its sockets are closed, so that
    /// nothing answers where the service no longer is. Gives the pid of the
    /// build stopped for it.
    fn follow_address(&mut self) -> Result<Option<u32>, Failure> {
        let address = self.address_now()?;
        if address.listen == self.wanted {
            return Ok(None);
        }
        let stopped = self.current.as_ref().map(|old| old.pid);
        self.stop_serving();
        let (was, now) = (shown(&self.wanted), shown(&address.listen));
        self.say(
            "note",
            match (was.is_empty(), now.is_empty()) {
                (true, _) => format!("LISTEN is {now} now"),
                (_, true) => format!("LISTEN is not set any more (it was {was})"),
                _ => format!("LISTEN is {now} now (it was {was})"),
            },
            json!({"was": texts(&self.wanted), "listen": texts(&address.listen)}),
        );
        self.set_address(address);
        Ok(stopped)
    }

    fn serve(&mut self) -> Result<Report, Failure> {
        // Before the files are first looked at: giong db up writes .env.
        self.start_stopped_databases();
        self.keep_databases();
        // In this order: whoever finds a runner in the list and no state of it
        // takes that for deleted.
        self.starting = true;
        self.write_state();
        devctl::register(&self.project.root);
        let mut watcher = Watcher::new(vec![self.project.root.clone()]);
        self.say_of_watcher(&mut watcher, false);
        self.links = self.env_links();
        if let Some(port) = self.ui {
            self.start_dashboard(port);
        }
        let changed_at = Instant::now();
        // Not given up for a save: it may compile the dependencies. Its start
        // may be, as any other.
        let watching = (!self.once).then_some(&mut watcher);
        self.rebuild(changed_at, &[], watching);
        if self.once {
            return self.wait_once();
        }
        if self.stop_asked() {
            return Ok(std::mem::replace(&mut self.report, Report::new("dev")));
        }
        if !self.json && !self.background {
            self.keys = Keys::start(&self.screen, self.address_to_open());
        }
        // The first build may have written Cargo.lock: not a change to build
        // again for. (A save during the build still is, and one that names
        // Cargo.lock too would not be given up for the save after it.)
        watcher.lock_seen();
        // Something under a directory not watched before is newer than the
        // build that read it: looked at without waiting for an event.
        let mut look = self.watch_packages(&mut watcher);
        self.say(
            "watching",
            format!(
                "watching {} for changes (Ctrl-C stops)",
                self.shown_roots(&watcher.watched())
            ),
            json!({"watch": watcher.mode(),
                   "roots": watcher.roots().iter().map(|r| r.display().to_string()).collect::<Vec<_>>()}),
        );
        let mut asked = None;
        let mut news = state::News::of(&self.project.root);
        loop {
            if let Some(keys) = self.keys.as_ref().filter(|_| self.served) {
                keys.tell();
            }
            // `giong db reset` asked for the database: a start follows.
            if self.let_go_asked() {
                self.restart_wanted = true;
            }
            // `giong dev wait` asked: the files are looked at now, and once
            // what changed is built and served (or failed), the time of the
            // look goes to dev.json, so the waiter knows that every save
            // made before it asked has had its build.
            let asks = self.wait_asked();
            asked = asks.or(asked);
            // A start was asked for: what changed (.env, by `giong db`) is
            // looked at now too, so one start does both.
            let due = self.restart_wanted;
            let again = self.restart_asked();
            if let Some((until, _)) = self.pause.as_mut().filter(|_| again && !due) {
                *until = Instant::now();
            }
            // The build starts right after a save, and is given up when
            // another one follows; the files settle before the next.
            watcher.hurry(self.deps_built && self.given_up == 0);
            let self_warms = self.warm.is_some();
            // From the moment a change is seen, the build that serves is
            // older than the files: status says so until the new one
            // serves, though the files may take a while to settle.
            let before = self.pause.map_or(self.build.state, |(_, before)| before);
            let look_again = std::mem::take(&mut look);
            // While what changed waits for a save, the files are watched as
            // at any other time.
            let left = self
                .pause
                .map(|(until, _)| until.saturating_duration_since(Instant::now()));
            let left = left.filter(|left| !left.is_zero());
            let now = match left {
                Some(_) => asks.is_some() || look_again,
                None => asked.is_some() || again || look_again || !self.unbuilt.is_empty(),
            };
            let changes = if now {
                watcher.look_now(&mut || self.change_seen())
            } else {
                // Given up as soon as `giong dev wait` asks, which then
                // waits for a look at the files rather than for this wait,
                // someone asks for an end, a start or the database, `giong check`
                // or `giong test` asks the warm build to make way, or a key
                // was typed. What has the name of a request already was not
                // taken as one ([`state::take`]): it would end every wait.
                let root = self.project.root.clone();
                let dir = state::dir(&root);
                let names = [WAIT_FILE, RESTART_FILE, STOP_FILE];
                let mut requests: Vec<PathBuf> = names.iter().map(|n| dir.join(n)).collect();
                requests.extend(self_warms.then(|| dir.join(warm::YIELD_FILE)));
                requests.retain(|r| !state::asked(r));
                // Both closures need the runner, and never run at once.
                let runner = RefCell::new(&mut *self);
                let mut first = true;
                let mut asked = || {
                    // An error of the service goes to dev.json while the
                    // runner waits, for the `giong dev status` that follows
                    // the request it answered.
                    runner.borrow().write_state_on_errors();
                    // Once in every wait whatever the time of `.giong` says:
                    // not every file system keeps it.
                    if std::mem::take(&mut first) || news.any() {
                        runner.borrow().write_state_if_asked();
                        if requests.iter().any(|r| state::asked(r))
                            || devctl::let_go_asked(&root).is_some()
                        {
                            return true;
                        }
                    }
                    runner.borrow().keys.as_ref().is_some_and(Keys::pending)
                };
                let mut seen = || runner.borrow_mut().change_seen();
                watcher.next_until(left.unwrap_or(POLL).min(POLL), &mut seen, &mut asked)
            };
            for note in watcher.take_notes() {
                self.say("note", note, json!({}));
            }
            if self.stop_asked() || self.project_deleted() {
                return Ok(std::mem::replace(&mut self.report, Report::new("dev")));
            }
            if self.missing_since.is_some() {
                // Every file looks deleted: nothing to build.
                std::thread::sleep(watch::POLL);
                continue;
            }
            self.reap();
            self.check_current();
            self.make_way_if_asked();
            self.tick_warm();
            self.write_state_on_errors();
            self.follow_links();
            let starts = self.starts;
            if let Some(changes) = self.due(changes, before, &mut watcher) {
                self.changed(changes, before, &mut watcher);
            }
            // Not when the changes started it already, or failed to. A start
            // that was given up is due once the files were looked at again.
            if self.restart_wanted && self.unbuilt.is_empty() && self.starts == starts {
                if self.has_program() {
                    self.restart(Instant::now(), Some(&mut watcher));
                } else {
                    // It may compile the dependencies, and is not given up.
                    self.deps_built = false;
                    self.rebuild(Instant::now(), &[], Some(&mut watcher));
                }
            }
            if self.local_changed {
                let had = watcher.watched();
                look = self.watch_packages(&mut watcher);
                self.say_new_roots(&had, &watcher);
            }
            // Not while a change waits for its build, or for a look.
            if self.unbuilt.is_empty() && !self.restart_wanted && !look {
                if let Some(at) = asked.take() {
                    self.own.answered();
                    self.synced_at = Some(at);
                    self.write_state();
                }
            }
        }
    }

    /// What there is to build or to start again for now: `changes`, with what
    /// changed before and has no build yet, but not what the project writes
    /// itself ([`Own`]). What may be that waits for a save first.
    fn due(
        &mut self,
        changes: Option<watch::Changes>,
        before: &'static str,
        watcher: &mut Watcher,
    ) -> Option<watch::Changes> {
        let seen_at = changes.as_ref().map_or_else(Instant::now, |c| c.seen_at);
        if let Some(changes) = changes {
            let more = !self.unbuilt.is_empty() || self.restart_wanted;
            let known = self.own.files().len();
            let mut own = std::mem::take(&mut self.own);
            let sorted = own.sort(&changes, &|p| self.is_code(p));
            self.own = own;
            if self.own.files().len() > known {
                watcher.know(&self.read, self.own.files());
            }
            if !sorted.learned.is_empty() {
                self.say_own(&sorted.learned);
            }
            for (path, after) in &sorted.later {
                self.say_later(path, *after);
            }
            self.unbuilt.extend(sorted.files);
            if self.unbuilt.is_empty() {
                self.build.state = before;
                self.write_state();
                return None;
            }
            if sorted.saved {
                self.pause = None;
            }
            if let Some(wait) = sorted.wait.filter(|_| !more) {
                self.say_waits(wait);
                self.pause = Some((Instant::now() + wait, before));
            }
        }
        if self.pause.is_some_and(|(until, _)| Instant::now() < until) {
            return None;
        }
        self.pause = None;
        // Without a change too: a build was given up, and the files are again
        // as they were when it began.
        let mut files = std::mem::take(&mut self.unbuilt);
        files.sort();
        files.dedup();
        (!files.is_empty()).then(|| watch::Changes {
            files,
            places: BTreeMap::new(),
            written: BTreeMap::new(),
            seen_at,
        })
    }

    /// Whether no service is taken for the one who wrote the file at `path`:
    /// the build reads it, or it has the service's settings.
    fn is_code(&self, path: &Path) -> bool {
        let named = ["Cargo.toml", "Cargo.lock", ".env"];
        self.read.contains(path) || named.iter().any(|name| path.ends_with(name))
    }

    /// Says what the project writes itself, as was found out now.
    fn say_own(&self, learned: &BTreeSet<PathBuf>) {
        let names = |p: &PathBuf| if p.is_dir() { p.join("*") } else { p.clone() };
        let shown: Vec<PathBuf> = learned.iter().map(names).collect();
        // What the build reads is watched even when git ignores it.
        let read = |p: &PathBuf| {
            self.read
                .iter()
                .any(|r| r.starts_with(p) || p.starts_with(r))
        };
        let advice = if learned.iter().any(read) {
            ""
        } else {
            " (list it in .gitignore if nobody edits it)"
        };
        self.say(
            "note",
            format!(
                "each build or start of the service writes {}: that is no change to build again \
                 for from now on, and a save at any other time is one{advice}",
                self.shown_roots(&shown)
            ),
            json!({"files": learned.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()}),
        );
    }

    /// Says what to do about a file that changed the same time after each start.
    fn say_later(&self, path: &Path, after: Duration) {
        let shown = match path.is_dir() {
            true => path.join("*"),
            false => path.to_path_buf(),
        };
        self.say(
            "note",
            format!(
                "{} changed {:.1} s after each of {} starts of the service: if it is the service \
                 that writes there, list it in .gitignore, or giong dev starts it again each time",
                self.shown_roots(&[shown]),
                after.as_secs_f64(),
                own::LATER_AFTER
            ),
            json!({"files": [path.display().to_string()]}),
        );
    }

    /// Says that a change waits for a save before it is built.
    fn say_waits(&self, wait: Duration) {
        self.say(
            "note",
            format!(
                "{} changed again while the service was built or started: waiting {} s for a \
                 save, to tell one from what the service writes itself",
                self.shown_roots(&self.unbuilt),
                wait.as_secs()
            ),
            json!({}),
        );
    }

    /// The `.env` files of the service that are links.
    fn env_links(&self) -> Vec<PathBuf> {
        let settings = self.settings.iter().map(|dir| dir.join(".env"));
        settings.filter(|env| env.is_symlink()).collect()
    }

    /// Starts the service again, and has the watcher look behind the links,
    /// when a `.env` became one or no longer is. The watcher skips links: to
    /// it one that was made is no change.
    fn follow_links(&mut self) {
        let links = self.env_links();
        if links != self.links {
            self.links = links;
            self.local_changed = true;
            self.restart_wanted = true;
        }
    }

    /// Says what the watcher has to say: why it polls, and that there are
    /// more files than it watches unless `said` already.
    fn say_of_watcher(&mut self, watcher: &mut Watcher, said: bool) {
        for note in watcher.take_notes() {
            self.say("note", note, json!({}));
        }
        if watcher.seen().truncated && !said {
            self.report.push(watch_limit());
            self.say(
                "warning",
                format!(
                    "more than {} files under the project and its path dependencies: only the \
                     first are watched, and what the build reads",
                    watch::MAX_FILES
                ),
                json!({}),
            );
        }
    }

    /// Has the watcher follow the packages of the last build, when they are
    /// not those of the build before it. This comes after the build, from
    /// cargo's own messages: it costs a save nothing, and nothing has to be
    /// asked of cargo first. A file saved in a new directory while the build
    /// ran is a change ([`Watcher::set_roots`]): true when there is one.
    fn watch_packages(&mut self, watcher: &mut Watcher) -> bool {
        if !std::mem::take(&mut self.local_changed) {
            return false;
        }
        // The settings may be a link to a file that several checkouts share.
        let mut read = self.read.clone();
        read.extend(self.env_links());
        let (mut roots, mut alone) = watch::watched(&self.project.root, &self.local, &read);
        if self.build.state == "failed" {
            // What was read before may be what broke the build, by being gone.
            let had = watcher.roots().iter().filter(|r| !roots.contains(r));
            let had: Vec<PathBuf> = had.cloned().collect();
            alone.still_made(watcher.alone(), &had);
            roots.extend(had);
        }
        watcher.know(&self.read, self.own.files());
        if roots == watcher.roots() && alone == *watcher.alone() {
            return false;
        }
        let said = watcher.seen().truncated;
        let newer = watcher.set_roots(roots, alone, self.build_began);
        self.say_of_watcher(watcher, said);
        newer
    }

    /// What is watched, as people read it: the project's whole path, then
    /// the others as seen from it, not every file of many.
    fn shown_roots(&self, roots: &[PathBuf]) -> String {
        let more = roots.len().saturating_sub(MOST_SHOWN);
        let shown: Vec<String> = roots
            .iter()
            .take(MOST_SHOWN)
            .map(|r| {
                if *r == self.project.root {
                    r.display().to_string()
                } else {
                    watch::relative(&self.project.root, r)
                }
            })
            .collect();
        let shown = shown.join(", ");
        if more == 0 {
            shown
        } else {
            format!("{shown} and {more} more")
        }
    }

    /// Says which directories, and which files outside of them, are watched
    /// since the last build, and which no longer are.
    fn say_new_roots(&self, had: &[PathBuf], watcher: &Watcher) {
        let mut new = watcher.watched();
        new.retain(|r| !had.contains(r));
        for (word, roots) in [
            ("watching", new),
            // Not a file that has come, and that a root shows since.
            ("no longer watching", watcher.without(had)),
        ] {
            if !roots.is_empty() {
                self.say(
                    "note",
                    format!("{word} {}", self.shown_roots(&roots)),
                    json!({"roots": watcher.roots().iter().map(|r| r.display().to_string()).collect::<Vec<_>>()}),
                );
            }
        }
    }

    /// Keeps the packages that cargo named in a build ([`build::Outcome`]).
    /// After a build that failed they may not be all of them: those of the
    /// last build stay. Cargo names none when it cannot read a manifest, and
    /// the package whose fix would mend that may be a new one: then what the
    /// manifests name by path is added.
    fn note_packages(&mut self, outcome: &mut build::Outcome) {
        let mut local = std::mem::take(&mut outcome.local);
        if !outcome.ok {
            if local.is_empty() {
                let from = [self.project.root.clone(), self.package_dir.clone()];
                local = project::declared_packages(from);
            }
            local.extend(self.local.iter().cloned());
        }
        // As the watcher names the files in them.
        let local = local.iter().map(|p| watch::resolved(p)).collect();
        if local != self.local {
            self.local = local;
            self.local_changed = true;
        }
    }

    /// Keeps the files that cargo says the last build read
    /// ([`build::files_read`]), but for what is made for the build (`target`)
    /// and what git keeps for itself: a build script that puts the commit
    /// into the program asks to run again for `.git/HEAD`, and a commit is no
    /// save. A file that is not there now is kept: a front end's watcher that
    /// empties `dist` writes it again. Cargo writes the list after its last
    /// word about the build, so this comes once the service has started, and
    /// waits for cargo to end.
    fn note_files(&mut self) {
        let due = std::mem::take(&mut self.read_due);
        let Some(exe) = self.exe.as_ref().filter(|_| due) else {
            return;
        };
        let since = Instant::now();
        let leaving = self.cargo_leaving.as_ref();
        while leaving.is_some_and(|cargo| !cargo.is_finished()) && since.elapsed() < CARGO_LEAVES {
            std::thread::sleep(Duration::from_millis(1));
        }
        let list = fs::read_to_string(exe.with_extension("d")).unwrap_or_default();
        if list == self.read_list {
            return;
        }
        let made = [&self.project.target_dir, &self.project.build_dir];
        let mut read = build::files_read(&list, &self.project.root);
        self.read_list = list;
        read.retain(|p| {
            !made.iter().any(|dir| p.starts_with(dir))
                && !p.components().any(|c| c.as_os_str() == ".git")
        });
        if read != self.read {
            self.read = read;
            self.local_changed = true;
        }
    }

    /// Whether a changed file can matter to the service only through its
    /// build ([`watch::build_only`]), by its place in its own package: a
    /// path dependency's tests and documentation are like the project's.
    fn build_only(&self, path: &Path) -> bool {
        let packages = self.local.iter().chain(std::iter::once(&self.project.root));
        // Outside of all of them there is the Cargo.toml of a dependency's
        // workspace ([`watch::roots`]).
        let package = watch::deepest(packages, path)
            .map(PathBuf::as_path)
            .or(path.parent());
        package.is_some_and(|dir| watch::build_only(dir, path))
    }

    /// Whether the program of the last build is there: `cargo clean` takes it
    /// away, and the dependencies with it.
    fn has_program(&self) -> bool {
        self.exe.as_ref().is_some_and(|exe| exe.is_file())
    }

    /// Builds or restarts for what changed, as the change asks.
    fn changed(&mut self, changes: watch::Changes, before: &'static str, watcher: &mut Watcher) {
        let (changed_at, changed) = (changes.seen_at, changes.files);
        let shown: Vec<String> = changed
            .iter()
            .take(3)
            .map(|p| watch::relative(&self.project.root, p))
            .collect();
        let more = changed.len().saturating_sub(3);
        self.say(
            "changed",
            format!(
                "{}{} changed",
                shown.join(", "),
                if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                }
            ),
            json!({"files": changed.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()}),
        );
        // It may name another workspace to read settings from.
        self.local_changed |= changed.iter().any(|p| p.ends_with("Cargo.toml"));
        self.local_changed |= watcher.moved(&changed);
        let while_built = |at| self.build_began <= at && at <= self.start_began;
        let written = |p: &PathBuf| fs::metadata(p).and_then(|m| m.modified());
        let found = |p: &PathBuf| watcher.made(p) && written(p).is_ok_and(while_built);
        self.found = changed.iter().all(found);
        match watch::classify(&changed) {
            // Without a binary of the code as it is, a change to .env builds:
            // the one from before a failed build is old code, and `git clean
            // -fdx` deletes it together with .env.
            Some(Change::Env) if self.has_program() => {
                // No build: the last one stands.
                self.build.state = before;
                self.restart(changed_at, Some(watcher));
            }
            Some(Change::Env | Change::Code) => self.rebuild(changed_at, &changed, Some(watcher)),
            None => {
                self.build.state = before;
                self.write_state();
            }
        }
    }

    /// `giong dev wait` asked (`.giong/wait`): the request is taken, and the
    /// time it was taken at is given. Every save the waiter made before it
    /// asked is on disk by then, so the look that follows sees it.
    fn wait_asked(&self) -> Option<u64> {
        let request = state::dir(&self.project.root).join(WAIT_FILE);
        state::take(&request).then(unix_ms)
    }

    /// Whether the service is to start again: `giong dev restart` or `giong
    /// db` asked (`.giong/restart`), or the key `r`, and no start answered
    /// yet ([`Dev::restart_answered`]).
    fn restart_asked(&mut self) -> bool {
        let request = state::dir(&self.project.root).join(RESTART_FILE);
        if state::asked(&request) {
            let who = state::read_to_string(&request).unwrap_or_default();
            // Before the request goes: an earlier `giong dev restart` that
            // finds none is done, unless the state says that a start comes.
            let wanted = std::mem::replace(&mut self.restart_wanted, true);
            self.write_state();
            if !state::take(&request) {
                // It would be a new request at every look.
                self.restart_wanted = wanted;
                return wanted;
            }
            let message = if who == RESTART_WORD {
                "giong dev restart asked for it: the service starts again"
            } else {
                "giong db changed the database: the service starts again on it"
            };
            self.say("note", message.into(), json!({}));
        }
        if self.keys.as_ref().is_some_and(Keys::restart) {
            self.say("note", "the service starts again".into(), json!({}));
            self.restart_wanted = true;
        }
        self.restart_wanted
    }

    /// The start that begins now, or the build it needed and that failed, is
    /// the answer to every request made until now. The caller writes the
    /// state, which says at once that it is under way or has failed.
    fn restart_answered(&mut self) {
        if self.restart_asked() {
            self.restart_wanted = false;
            self.restart_taken_at = Some(unix_ms());
        }
    }

    /// `giong db reset` asked for the SQLite file (`.giong/let-go`), which
    /// SQLite gives to nobody while a service has it open: stops the service,
    /// waits until the request is gone, and says that a start is due. Whoever
    /// asked may be killed or hang: it is not waited for then. Connections wait
    /// in the queue of the shared sockets meanwhile.
    fn let_go_asked(&mut self) -> bool {
        let root = self.project.root.clone();
        let request = state::dir(&root).join(LET_GO_FILE);
        match devctl::let_go_asked(&root) {
            None => return false,
            Some(pid) if started(pid).is_none() => {
                let _ = fs::remove_file(&request);
                return false;
            }
            Some(_) => {}
        }
        self.say(
            "note",
            "giong db reset needs the database: the service stops until it is done".into(),
            json!({}),
        );
        self.starting = true;
        if let Some(old) = self.current.take() {
            self.retire(old);
            if let Some(r) = self.retiring.last_mut() {
                r.stopped = true;
            }
        }
        let stop = state::dir(&root).join(STOP_FILE);
        let until = Instant::now() + LET_GO_AT_MOST;
        let (mut told, mut looked) = (None, Instant::now());
        while let Some(pid) =
            devctl::let_go_asked(&root).filter(|_| !state::asked(&stop) && !self.quits())
        {
            self.reap();
            // Whoever asked reads there which services still run.
            if told != Some(self.retiring.len()) {
                told = Some(self.retiring.len());
                self.write_state();
            }
            if looked.elapsed() >= Duration::from_secs(1) {
                looked = Instant::now();
                if looked >= until || started(pid).is_none() {
                    let _ = fs::remove_file(&request);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.starting = false;
        true
    }

    /// Starts again the database containers the last `giong dev stop`
    /// stopped (`.giong/processes.json`), with `giong db up`, which waits
    /// until they answer: the service would otherwise start without its
    /// database. One that does not start is a warning with the fix.
    fn start_stopped_databases(&mut self) {
        let root = self.project.root.clone();
        let stopped = crate::procs::stopped_by_dev(&root);
        let packages = self.project.package_dirs();
        let mut members: std::collections::BTreeMap<PathBuf, Vec<String>> = Default::default();
        for e in crate::procs::list(&root) {
            if e.kind == "db" && e.is_safe() && stopped.contains(&e.name) {
                if let Some(dir) = e.folder(&root, &packages) {
                    members.entry(dir).or_default().push(e.name);
                }
            }
        }
        for (dir, names) in members {
            self.start_databases_of(&dir, &names);
        }
    }

    /// `giong db up` in `dir`, the package the containers `names` are for.
    fn start_databases_of(&mut self, dir: &Path, names: &[String]) {
        let shown = names.join(", ");
        self.say(
            "note",
            format!("starting {shown} again, which giong dev stop stopped (giong db up)"),
            json!({"containers": names}),
        );
        let ran = crate::project::this_giong().and_then(|exe| {
            Process::new(exe)
                .args(["db", "up", "--json"])
                .current_dir(dir)
                .env_remove(devctl::BACKGROUND_VAR)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
        });
        let doc = ran
            .as_ref()
            .ok()
            .and_then(|o| giong_json::parse_bytes(&o.stdout).ok())
            .unwrap_or(Value::Null);
        if doc["ok"] == true {
            for d in doc["data"]["databases"].as_array().into_iter().flatten() {
                self.say(
                    "note",
                    format!(
                        "{} {} ({}) on 127.0.0.1:{}",
                        d["engine"].as_str().unwrap_or("database"),
                        d["container"].as_str().unwrap_or(""),
                        d["action"].as_str().unwrap_or("started"),
                        d["port"]
                    ),
                    json!({"container": d["container"], "action": d["action"]}),
                );
            }
            return;
        }
        let why = match &ran {
            Err(e) => format!("giong db up cannot be run: {e}"),
            Ok(_) => doc["error"]["message"]
                .as_str()
                .map(String::from)
                .or_else(|| {
                    doc["findings"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|f| f["severity"] == "error")
                        .and_then(|f| f["title"].as_str().map(String::from))
                })
                .unwrap_or_else(|| "giong db up failed".to_string()),
        };
        let finding = Finding::new(
            Code::DB_START_FAILED,
            Severity::Warning,
            format!("{shown}, which giong dev stop stopped, did not start again: {why}"),
        )
        .fix(
            "run giong db up and follow its fix; giong dev restarts the service when it \
             writes .env",
        );
        self.say(
            "warning",
            finding.title.clone(),
            json!({"code": finding.code.to_string(), "detail": finding.detail, "fix": finding.fix}),
        );
        self.report.push(finding);
    }

    /// A change was seen: until a build of it serves, `giong dev status`
    /// says `building` (the files may still be settling, then cargo runs).
    fn change_seen(&mut self) {
        // The warm build stops at once: it must not hold cargo's lock when
        // the build of this change wants it.
        let stopped = self.warm.as_mut().is_some_and(warm::Warm::interrupt);
        if self.build.state != "building" || stopped {
            self.build.state = "building";
            self.write_state();
        }
    }

    /// `giong check` or `giong test` is about to start cargo: the warm
    /// build stops now and starts again once the runner has been idle.
    fn make_way_if_asked(&mut self) {
        let Some(w) = self.warm.as_mut() else { return };
        let request = state::dir(&self.project.root).join(warm::YIELD_FILE);
        if !state::take(&request) {
            return;
        }
        if w.interrupt() {
            self.write_state();
        }
    }

    /// `--warm`: reaps the warm build that ended and starts the next one
    /// once the runner is idle. Waits while the build store's pass holds
    /// cargo's lock on the build directory.
    fn tick_warm(&mut self) {
        let busy = self
            .store_pass
            .as_ref()
            .is_some_and(|(handle, _)| !handle.is_finished());
        let another_toolchain = || self.toolchain.changed();
        let warm = self.warm.as_mut();
        if warm.is_some_and(|w| w.tick(busy, another_toolchain)) {
            self.write_state();
        }
        if self.warm.as_mut().is_some_and(warm::Warm::asked) {
            self.screen.over_a_question();
            self.say(
                "note",
                "what --warm builds ahead asks for something at the terminal, and was ended: \
                 giong check and giong test ask for it when they run"
                    .into(),
                json!({}),
            );
        }
    }

    /// Reads no key while `on` ([`Keys::pause`]).
    fn keys_pause(&self, on: bool) {
        if let Some(keys) = &self.keys {
            keys.pause(on);
        }
    }

    /// Whether the key `q` was typed.
    fn quits(&self) -> bool {
        self.keys.as_ref().is_some_and(Keys::quit)
    }

    /// `giong dev stop` (`.giong/stop`) or the key `q` asked this runner to
    /// stop.
    fn stop_asked(&mut self) -> bool {
        if self.quits() {
            self.say("stopping", "stopping".into(), json!({}));
            // The person saw what went wrong as it happened.
            self.report = Report::new("dev").quiet();
            return true;
        }
        let request = state::dir(&self.project.root).join(STOP_FILE);
        if !state::take(&request) {
            return false;
        }
        self.say("stopping", "giong dev stop asked to stop".into(), json!({}));
        true
    }

    /// Whether the project's directory was deleted or moved: a coding agent removes its
    /// git worktree when the work is merged, without `giong dev stop`, and
    /// nothing could stop this runner afterwards (its state file went with
    /// the directory). It has to stay away for [`DELETED_AFTER`]: a network
    /// drive comes back. The database containers of the project stop too,
    /// their data kept, as `giong dev stop` does.
    fn project_deleted(&mut self) -> bool {
        let gone = fs::metadata(&self.project.root)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if !gone {
            self.missing_since = None;
            // Read while it can be: the list is in the project too.
            if self.kept_at.elapsed() >= watch::RESCAN {
                self.keep_databases();
            }
            return false;
        }
        let since = *self.missing_since.get_or_insert_with(Instant::now);
        if since.elapsed() < DELETED_AFTER {
            return false;
        }
        self.say(
            "stopping",
            format!(
                "{} was deleted or moved: nothing left to serve",
                self.project.root.display()
            ),
            json!({}),
        );
        for e in self
            .kept
            .entries()
            .iter()
            .filter(|e| e.kind == "db" && e.is_safe())
        {
            let _ = Process::new(&e.engine)
                .args(["stop", &e.name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        true
    }

    /// Builds, and restarts if the build worked, unless the build is the
    /// one that serves and nothing else `changed` that it may read.
    /// With a `watcher`, the build is given up when a newer save lands, and a
    /// start that takes long too: the next turn of [`Dev::serve`] builds for
    /// both.
    fn rebuild(
        &mut self,
        changed_at: Instant,
        changed: &[PathBuf],
        mut watcher: Option<&mut Watcher>,
    ) {
        let deleted = self.exe.is_some() && !self.has_program();
        if deleted || changed.iter().any(|p| watch::builds_dependencies(p)) {
            self.deps_built = false;
        }
        let may = self.deps_built && self.given_up < GIVE_UP_AT_MOST;
        let built = self.build_once(changed_at, watcher.as_deref_mut(), may);
        match built {
            Built::Yes => {}
            Built::Failed => {
                self.given_up = 0;
                return;
            }
            Built::GivenUp => {
                self.given_up += 1;
                self.unbuilt = changed.to_vec();
                return;
            }
        }
        let kept = if self.restart_asked() {
            None
        } else {
            self.same_build_serves(changed)
        };
        if let Some(pid) = kept {
            self.given_up = 0;
            self.write_state();
            self.say(
                "note",
                format!(
                    "the new build is the same as the one that serves (pid {pid}), and nothing \
                     else changed that a service reads: it keeps serving"
                ),
                json!({"pid": pid}),
            );
            // The files as they are now serve: whoever follows the events
            // after a save gets `ready`, whether or not it restarted.
            self.say_ready(changed_at, pid, true);
        } else {
            self.restart(changed_at, watcher);
        }
        self.note_files();
    }

    /// The `ready` event: the build of the files as they are now serves,
    /// a new one (`kept` false) or the one that served, kept because the
    /// new build came out the same.
    fn say_ready(&mut self, changed_at: Instant, pid: u32, kept: bool) {
        // `--warm`: this state is warmed once the runner has been idle.
        if let Some(w) = self.warm.as_mut() {
            w.settled();
            self.write_state();
        }
        let took = changed_at.elapsed();
        let addrs = texts(&self.listen);
        let on = texts(&self.addresses);
        self.say(
            "ready",
            format!(
                "ready in {:.1} s{}{}",
                took.as_secs_f64(),
                if on.is_empty() {
                    String::new()
                } else {
                    format!(", on http://{}", on.join(", http://"))
                },
                if kept {
                    " (the build that served is kept)"
                } else {
                    ""
                }
            ),
            json!({"pid": pid, "took_ms": took.as_millis() as u64, "listen": addrs,
                   "addresses": on, "restarts": self.restarts, "kept": kept}),
        );
    }

    /// The pid of the build that serves, when `changed` holds only files a
    /// service cannot read while it runs ([`watch::build_only`]), or that
    /// were as they are when it started ([`Dev::found`]), and the
    /// binary cargo just made has the same bytes as the one it runs: a
    /// restart would start the same program with the same environment. In
    /// any doubt (no fingerprint, a file it cannot read) it restarts, and
    /// when `.env.example` now names another address.
    fn same_build_serves(&self, changed: &[PathBuf]) -> Option<u32> {
        let current = self.current.as_ref()?;
        let serving = current.fingerprint.as_ref()?;
        if changed.is_empty() || !(self.found || changed.iter().all(|p| self.build_only(p))) {
            return None;
        }
        if !self.address_now().is_ok_and(|a| a.listen == self.wanted) {
            return None;
        }
        let mut built = File::open(self.exe.as_deref()?).ok()?;
        serving.is_of(&mut built).then_some(current.pid)
    }

    /// `--once`: the service runs until it exits.
    fn wait_once(&mut self) -> Result<Report, Failure> {
        if self.current.is_none() {
            // The build failed or the service did not start: the findings
            // say why, unless the start was given up for `giong dev stop`.
            self.stop_asked();
            self.report.data("build", self.build_json());
            return Ok(std::mem::replace(&mut self.report, Report::new("dev")));
        }
        let status = loop {
            let service = self.current.as_mut();
            match service.and_then(|s| s.child.try_wait().transpose()) {
                None if self.stop_asked() => {
                    return Ok(std::mem::replace(&mut self.report, Report::new("dev")));
                }
                None => {
                    self.write_state_if_asked();
                    std::thread::sleep(POLL);
                }
                Some(ended) => break ended.ok(),
            }
        };
        if let Some(service) = self.current.take() {
            self.service_ended(&service, status);
        }
        self.report.data("build", self.build_json());
        self.report
            .data("exit_code", json!(status.and_then(|s| s.code())));
        Ok(std::mem::replace(&mut self.report, Report::new("dev")))
    }

    /// Finds out again whether the next cargo builds in the sandbox, as
    /// [`Sandbox::decide`] does, and has rustup install a toolchain that the
    /// project names since the last build. That can take minutes, and is ended
    /// for `giong dev stop` and the key `q`. A save does not end it: rustup goes
    /// on with no install that was ended ([`build::not_begun`] says what to do
    /// then), and the next build needs that toolchain too.
    ///
    /// An error is what became of the build, when that is known by now.
    fn decide_again(
        &mut self,
        progress: Option<&Progress>,
        saved: &mut dyn FnMut() -> bool,
    ) -> Result<(), Ran> {
        let from = self.sandbox.asks_again(&self.project);
        let toolchain =
            (self.toolchain.changed()).then(|| Stamps::of(Sandbox::toolchains(&self.project)));
        if from.is_none() && toolchain.is_none() {
            return self.sandbox.decide(&self.project, None).map_err(Err);
        }
        let stop = state::dir(&self.project.root).join(STOP_FILE);
        let quiet = toolchain.is_none() || progress.is_some_and(Progress::draws);
        let (began, mut told) = (Instant::now(), 0);
        let asks = Project::asks(&self.project.root, &[]);
        let out = build::ask(asks, progress.map(Progress::listener), &mut || {
            self.write_state_if_asked();
            let waits = began.elapsed();
            if !quiet && tell_again(waits, &mut told) {
                let message = format!(
                    "cargo has not started after {} s: rustup installs the toolchain that the \
                     project now names",
                    waits.as_secs()
                );
                self.say("building", message, json!({"compiled": 0}));
            }
            (toolchain.is_none() && saved()) || self.quits() || state::asked(&stop)
        });
        let out = match out {
            Ok(Some(out)) => out,
            Ok(None) => return Err(Ok(build::Outcome::ended())),
            Err(why) => return Err(Err(why)),
        };
        let failed = !out.status.success();
        if let Some(toolchain) = toolchain {
            // Nor would the build's own cargo start without it. And that one a
            // save may end, so this one tries again before the next build.
            if failed {
                return Err(Ok(build::not_begun(&out.stderr)));
            }
            self.toolchain = toolchain;
            // It compiles them again, though no file that is watched says so.
            self.deps_built = false;
            if let Some(warm) = &mut self.warm {
                warm.has_another_toolchain();
            }
        }
        let asked = from.map(|from| (from, Project::said(&out)));
        let decided = self.sandbox.decide(&self.project, asked);
        decided.map_err(|why| match why.code {
            Code::CARGO_FAILED if failed => Ok(build::not_begun(&out.stderr)),
            _ => Err(why),
        })
    }

    /// Says that a build starts, and what is new about its sandbox.
    fn say_building(&mut self) {
        let new = self.sandbox.said.as_ref() != Some(&self.sandbox.switch);
        let (notes, building) = self.sandbox.news();
        for note in notes {
            self.say("note", note, json!({}));
        }
        let fields = json!({"build_sandbox": self.sandbox.switch.to_json()});
        self.say("build", building.into(), fields);
        // `giong dev status` says it as well while the build runs.
        if new {
            self.write_state();
        }
    }

    /// Builds; on failure the diagnostics are shown and the build that
    /// served is stopped ([`Dev::fail`]). If it `may`, a save that the
    /// `watcher` sees while it builds ends it, and what a build older than the
    /// files says is not shown.
    fn build_once(
        &mut self,
        changed_at: Instant,
        watcher: Option<&mut Watcher>,
        may: bool,
    ) -> Built {
        // A failure before this change no longer says why nothing serves:
        // this build will (or it serves). Said before the store's pass
        // stops, which can take a moment.
        self.failure = None;
        self.starting = false;
        self.build = BuildState {
            state: "building",
            started_at: unix_ms(),
            ..BuildState::default()
        };
        self.warnings.clear();
        // Nothing warms while the runner builds.
        if let Some(w) = self.warm.as_mut() {
            w.building();
        }
        self.write_state();
        // The time of the file just written is the file system's own clock,
        // which runs a few milliseconds behind the system's.
        self.build_began = fs::metadata(state::dir(&self.project.root).join("dev.json"))
            .and_then(|m| m.modified())
            .unwrap_or_else(|_| SystemTime::now());
        // Cargo would wait for the store's pass to let go of its lock.
        self.stop_store_pass();
        let mut progress = Progress::start(&self.screen);
        let mut may = may;
        let mut watcher = watcher;
        let decided = self.decide_again(progress.as_ref(), &mut || {
            let watcher = watcher.as_deref_mut().filter(|_| may);
            watcher.is_some_and(|w| w.saved_since(false))
        });
        may &= self.deps_built;
        if !matches!(&decided, Err(Ok(ran)) if ran.given_up) {
            self.say_building();
        }
        let mut cargo_args = vec![
            "--package".to_string(),
            self.package.clone(),
            "--bin".to_string(),
            self.bin.clone(),
        ];
        if self.release {
            cargo_args.push("--release".into());
        }
        // A release build has giong's socket hand-off, and giong-web's
        // Record, only with their `dev` features: on for giong dev's own
        // builds (debug builds always have them, so --prod-like adds them
        // too only for the same build either way).
        if self.release || self.prod_like {
            #[cfg(unix)]
            let sockets = giong_takes_sockets(&self.project);
            #[cfg(not(unix))]
            let sockets = false;
            for (crate_name, feature) in dev_features(&self.project.metadata, &self.package) {
                let wanted = if crate_name == "giong" {
                    sockets
                } else {
                    has_dev_feature(&self.project, crate_name)
                };
                if wanted {
                    cargo_args.push("--features".into());
                    cargo_args.push(feature);
                }
            }
        }
        let root = self.project.root.clone();
        let env = if self.release {
            None
        } else {
            build::incremental_in_ci(&root, build::FOR_DEV)
        };
        let env = env.as_slice();
        let mut terminal = match (self.background || !has_terminal(), may) {
            (true, _) => Terminal::None,
            // A build of the dependencies may have to fetch them, and cargo
            // then asks for a password at the terminal. Windows does not tell
            // when it does.
            (false, false) if cfg!(windows) => Terminal::Asks,
            (false, _) => Terminal::Written,
        };
        // Cargo would make one under another name and rename it. Windows refuses
        // that while anything has a file in it open: a virus scanner, or the
        // look for changes here. Where this fails too, cargo says why.
        #[cfg(windows)]
        for dir in [&self.project.target_dir, &self.project.build_dir] {
            let _ = build::as_cargo_makes(dir);
        }
        let began = Instant::now();
        let mut told = 0;
        let mut again = false;
        // What is typed before it can be answered is not for the keys.
        let may_ask = !may;
        let mut ran = loop {
            if let Err(ran) = decided {
                break ran;
            }
            self.keys_pause(may_ask || again);
            let said = || progress.as_ref().map(Progress::listener);
            let no_lock = self.fill_from_store(said(), terminal);
            // Whoever answers a question, or brings giong dev back to where it
            // can be asked, takes minutes for it. A dependency that was saved
            // meanwhile, with the project's line of the sandbox, is not to be
            // built outside it.
            if no_lock.is_none() {
                // (rustup asks nothing, and `q` ends it.)
                self.keys_pause((may_ask || again) && !self.toolchain.changed());
                let decided = self.decide_again(progress.as_ref(), &mut || {
                    let watcher = watcher.as_deref_mut().filter(|_| may);
                    watcher.is_some_and(|w| w.saved_since(false))
                });
                if let Err(ran) = decided {
                    break ran;
                }
                self.keys_pause(may_ask || again);
                may &= self.deps_built;
                if self.sandbox.said.as_ref() != Some(&self.sandbox.switch) {
                    self.say_building();
                }
            }
            let switch = self.sandbox.switch.clone();
            // `giong dev stop` ends any build, a save only one of the project's
            // own code. So does the key `q`: no key is read during the others.
            let stop = state::dir(&self.project.root).join(STOP_FILE);
            let keys = self.keys.as_ref();
            // The progress line says as much already.
            let quiet = may || progress.as_ref().is_some_and(Progress::draws);
            let mut seen = 0;
            let mut give_up = |compiled: usize| {
                self.write_state_if_asked();
                // Also when the build goes on: a save that is taken back before
                // it ends is one that it may have read.
                let saved = watcher.as_deref_mut().is_some_and(|w| w.saved_since(false));
                // Nothing is said below a question that waits for its answer.
                let waits = again && compiled == std::mem::replace(&mut seen, compiled);
                if !quiet && !waits {
                    if let Some(message) = still_building(began.elapsed(), &mut told, compiled) {
                        self.say("building", message, json!({"compiled": compiled}));
                    }
                }
                (may && saved) || keys.is_some_and(Keys::quit) || state::asked(&stop)
            };
            let ran = match no_lock {
                Some(outcome) => Ok(outcome),
                None => build::run_for_service(
                    &root,
                    &cargo_args,
                    env,
                    &switch,
                    said(),
                    terminal,
                    &mut give_up,
                ),
            };
            match ran {
                // Such as git, for a dependency that was fetched before and is
                // gone, or that a save has just named.
                Ok(o) if o.asks => {
                    if let Some(until) = o.scripts_until {
                        self.own.scripts_ran(self.build_began, until, true);
                    }
                    self.screen.over_a_question();
                    let front = in_front();
                    let when = if front {
                        "again, so that it can be answered"
                    } else {
                        "again when giong dev is brought back to it (fg)"
                    };
                    self.say(
                        "note",
                        format!("the build asks for something at the terminal: {when}"),
                        json!({}),
                    );
                    // A save ends the build again, which may have mended the
                    // build script that asks, but no git: what is typed of a
                    // password then would be shown.
                    may &= progress.as_ref().is_some_and(|p| !p.may_ask());
                    if let Some(progress) = &mut progress {
                        progress.makes_way();
                    }
                    (terminal, again) = (Terminal::Asks, true);
                    // For what asks from the background the kernel stops all of
                    // giong dev, and the service with it.
                    while !in_front() && !self.quits() && !state::asked(&stop) {
                        self.write_state_if_asked();
                        let saved = watcher.as_deref_mut().map(|w| w.saved_since(false));
                        if may && saved == Some(true) {
                            break;
                        }
                        std::thread::sleep(POLL);
                    }
                }
                ran => break ran,
            }
        };
        self.keys_pause(false);
        // The last writes of its scripts too, before what the files held is
        // forgotten ([`Watcher::build_over`]).
        let saved = watcher.is_some_and(|w| w.saved_since(true));
        if may && saved {
            ran = of_older_files(ran);
        }
        drop(progress);
        let outcome = match ran {
            Ok(mut o) => {
                if let Some(until) = o.scripts_until {
                    self.own.scripts_ran(self.build_began, until, o.given_up);
                }
                if o.given_up && o.alarms.is_empty() {
                    if again {
                        self.screen.over_a_question();
                    }
                    return Built::GivenUp;
                }
                self.note_packages(&mut o);
                self.cargo_leaving = o.leaving.take();
                o
            }
            Err(f) => {
                self.build.state = "failed";
                self.build.error = Some(f.what.clone());
                self.build.finished_at = Some(unix_ms());
                self.exe = None;
                let finding = Finding::new(f.code, Severity::Error, f.what).fix(f.fix);
                // While giong dev watches, the next save may well build.
                if self.once {
                    self.report.push(finding.clone());
                }
                let fields = json!({"findings": [finding.to_json()]});
                self.fail("build_failed", "build", finding, fields, None);
                return Built::Failed;
            }
        };
        for f in &outcome.alarms {
            buildbox::add_refusal(&mut self.alarms, f.clone());
        }
        self.alarms.truncate(ALARMS);
        self.last_alarms = outcome.alarms;
        let errors = outcome
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .count();
        let warnings = outcome
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Warning)
            .count();
        // The compiler reached the code of the service: its dependencies stand.
        self.deps_built |= outcome.ok
            || outcome
                .findings
                .iter()
                .filter_map(|f| f.place.as_ref())
                .any(|p| self.is_own_code(&p.file));
        self.build.finished_at = Some(unix_ms());
        self.build.took_ms = Some(changed_at.elapsed().as_millis() as u64);
        self.build.errors = errors;
        self.build.warnings = warnings;
        self.warnings = outcome
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Warning)
            .take(FIRST_WARNINGS)
            .map(|f| {
                let v = f.to_json();
                json!({"code": v["code"], "title": v["title"], "file": v["file"],
                       "line": v["line"], "column": v["column"]})
            })
            .collect();
        let failure = (!outcome.ok).then(|| why::build_failure(&outcome.findings));
        if !self.json {
            // Errors first, as cargo would show them, in colour. (What the
            // sandbox refused first is in the failure, which comes last, unless
            // that left some of it out.)
            let last = failure.as_ref().and_then(|(why, _)| {
                let is = |f: &Finding| (f.code, &f.title) == (why.code, &why.title);
                let first = outcome.findings.iter().position(is);
                first.filter(|i| why::shows_all(&outcome.findings[*i]))
            });
            for (i, r) in outcome.rendered.iter().enumerate() {
                if last != Some(i) {
                    self.screen.text(r);
                }
            }
            // cargo that failed before the compiler said anything (a build
            // script, a crate it cannot fetch): what it printed was read, not
            // passed on.
            for f in &outcome.findings {
                if f.code == Code::CARGO_FAILED {
                    self.screen.text(&format!("{}\n", f.detail));
                }
            }
        }
        if let Some((finding, first_errors)) = failure {
            self.build.state = "failed";
            self.build.error = outcome.findings.first().map(|f| clip_message(&f.title));
            self.exe = None;
            let fields = json!({"findings": outcome.findings.iter().map(Finding::to_json).collect::<Vec<_>>()});
            self.build.first_errors = first_errors;
            if self.once {
                for mut f in outcome.findings {
                    if !self.json {
                        // The terminal has the compiler's or cargo's text
                        // already, or the sandbox's in the failure.
                        f.detail.clear();
                    }
                    self.report.push(f);
                }
            }
            self.fail("build_failed", "build", finding, fields, None);
            return if outcome.given_up {
                Built::GivenUp
            } else {
                Built::Failed
            };
        }
        let exe = outcome
            .executables
            .iter()
            .find(|(_, name)| *name == self.bin)
            .or_else(|| outcome.executables.first())
            .map(|(p, _)| p.clone());
        let Some(exe) = exe else {
            let what = format!("cargo built no binary named {}", self.bin);
            self.build.state = "failed";
            self.build.error = Some(what.clone());
            self.exe = None;
            let finding = Finding::new(Code::BUILD_FAILED, Severity::Error, what)
                .fix("check the [[bin]] targets of Cargo.toml, or name one with --bin");
            let fields = json!({"findings": [finding.to_json()]});
            self.fail("build_failed", "build", finding, fields, None);
            return Built::Failed;
        };
        self.exe = Some(exe);
        self.read_due = true;
        // Written by the caller: until the new build serves (or the one
        // that serves is kept), status still says `building`.
        self.build.state = "ok";
        self.say(
            "built",
            format!(
                "built in {:.1} s{}",
                outcome.took.as_secs_f64(),
                if warnings > 0 {
                    format!(
                        " ({warnings} {})",
                        if warnings == 1 { "warning" } else { "warnings" }
                    )
                } else {
                    String::new()
                }
            ),
            json!({"took_ms": outcome.took.as_millis() as u64, "warnings": warnings,
                   "build_sandbox": self.sandbox.switch.to_json()}),
        );
        Built::Yes
    }

    /// Starts the latest build and retires the running one once the new one
    /// accepts (or first, without shared sockets). With a `watcher`, a start
    /// that takes long is given up when a file is saved: the next turn of
    /// [`Dev::serve`] looks at what changed and starts then.
    fn restart(&mut self, changed_at: Instant, mut watcher: Option<&mut Watcher>) {
        let Some(exe) = self.exe.clone() else {
            return;
        };
        if let Some(w) = watcher.as_deref_mut() {
            w.build_over();
        }
        // With the end of the running build, when that comes first.
        let began = SystemTime::now();
        self.restart_answered();
        // Said before the running build is asked to end: with `dev.json` as it
        // was, whoever looks meanwhile finds a service that stopped by itself.
        self.starting = true;
        self.write_state();
        let mut stopped_first = match self.follow_address() {
            Ok(stopped) => stopped,
            Err(f) => return self.cannot_start(f, None),
        };
        let shared = self.shares_sockets();
        if !shared {
            if let Some(old) = self.current.take() {
                stopped_first = Some(old.pid);
                self.stop_now(old);
            }
            self.wait_for_stopped();
        }
        #[cfg(unix)]
        if let Err(f) = self.bind() {
            return self.cannot_start(f, stopped_first);
        }
        let first = self.starts == 0;
        // The clock of a file system runs a few milliseconds behind.
        self.start_began = SystemTime::now() - Duration::from_millis(20);
        let started = if shared {
            self.start(&exe, shared, watcher)
        } else {
            self.start_where_free(&exe, watcher)
        };
        // A start that was given up is due, and status goes on saying
        // `starting` until the next turn, which follows at once.
        let again = matches!(started, Err(NotStarted::GivenUp));
        self.own.started(began, again);
        self.restart_wanted |= again;
        self.starting = again;
        self.given_up = if again { self.given_up + 1 } else { 0 };
        match started {
            Ok(service) => {
                let pid = service.pid;
                if let Some(old) = self.current.replace(service) {
                    self.retire(old);
                }
                if !first {
                    self.restarts += 1;
                }
                self.served = true;
                self.failure = None;
                self.write_state();
                ends_with_us(Role::Starting, None);
                self.say_other_ports();
                self.say_ready(changed_at, pid, false);
                // After "ready", so clients do not wait for it; before any
                // next build, which runs on this thread.
                if let Some(s) = self.current.as_mut() {
                    s.fingerprint = fingerprint(&running_binary(s));
                }
                self.note_files();
                self.start_store_pass();
            }
            Err(NotStarted::Failed(finding)) => {
                ends_with_us(Role::Starting, None);
                self.report.push(finding.clone());
                let fields = json!({"finding": finding.to_json()});
                self.fail("start_failed", "start", finding, fields, stopped_first);
            }
            Err(NotStarted::GivenUp) => {}
        }
    }

    /// A start that failed before the service was started: `LISTEN` is no
    /// address, or it cannot be bound. The next save tries again.
    fn cannot_start(&mut self, f: Failure, stopped: Option<u32>) {
        self.starting = false;
        let finding = Finding::new(f.code, Severity::Error, f.what).fix(f.fix);
        self.report.push(finding.clone());
        let fields = json!({"finding": finding.to_json()});
        self.fail("start_failed", "start", finding, fields, stopped);
    }

    /// The change did not serve, or the service stopped: the build that
    /// served is stopped too and the port closes (giong dev never serves code
    /// older than the files), and the cause goes to the terminal, the event
    /// and `.giong/dev.json` for `giong dev status` and the dashboard. The
    /// next save builds and starts again.
    fn fail(
        &mut self,
        event: &str,
        stage: &'static str,
        finding: Finding,
        mut fields: Value,
        stopped_before: Option<u32>,
    ) {
        if stage == "build" {
            self.restart_answered();
        }
        let pid = self.current.as_ref().map(|old| old.pid);
        self.stop_serving();
        let stopped = pid.or(stopped_before);
        let failed = Failed {
            stage,
            finding,
            errors: if stage == "build" {
                self.build.first_errors.clone()
            } else {
                Vec::new()
            },
            at: unix_ms(),
            stopped,
        };
        fields["serving"] = json!(false);
        fields["stopped_pid"] = json!(stopped);
        fields["failure"] = failed.to_json();
        let code = failed.finding.code;
        let until = match stage {
            "build" if code != Code::BUILD_FAILED => "until a build goes through",
            "build" => "until the code compiles",
            "start" => "until a save builds one that starts",
            _ => "until a save starts it again",
        };
        let message = format!(
            "{}: {}; {}nothing serves {until}",
            failed.finding.code,
            failed.finding.title,
            match stopped {
                Some(pid) => format!("the previous build (pid {pid}) was stopped too: "),
                None => String::new(),
            },
        );
        let fix = failed.finding.fix.clone();
        let refused = (code == Code::BUILD_REFUSED).then(|| failed.finding.detail.clone());
        self.failure = Some(failed);
        self.write_state();
        self.say(event, message, fields);
        if !self.json {
            // Up to an empty line: what is behind it has been printed.
            let refused = refused.iter().flat_map(|r| r.lines());
            for l in refused.take_while(|l| !l.is_empty()) {
                self.screen.say("", false, &format!("  {}", l.trim()));
            }
            if !fix.is_empty() {
                self.screen.say("fix", false, &format!("  fix: {fix}"));
            }
        }
    }

    /// Stops the build that serves, and closes the listening sockets (bound
    /// again at the next start), so that a client is refused at once instead
    /// of waiting in a queue that nobody takes from. Requests it has taken get
    /// `--grace` to finish, and nothing waits for them here. Only Linux can
    /// close the port meanwhile: elsewhere it stays open until that build
    /// ends, and a client that comes in between waits, for the next build when
    /// one starts by then ([`Dev::closing`]).
    #[cfg_attr(not(unix), allow(unused_mut))]
    fn stop_serving(&mut self) {
        let mut old = self.current.take();
        #[cfg(unix)]
        let sockets = {
            if let Some(old) = old.as_mut() {
                // Takes no connection that its end would then cut.
                Self::stop_accepting(old);
            }
            std::mem::take(&mut self.listeners)
        };
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            // All of none, when nothing served already.
            if sockets
                .iter()
                .all(|s| crate::devsock::close_port(s.as_fd()))
                && (old.is_none() || !sockets.is_empty())
            {
                if let Some(old) = old {
                    self.retire(old);
                }
                return;
            }
        }
        // Builds replaced earlier hold a copy of the listening socket too.
        let own = &mut self.own;
        self.retiring.retain_mut(|r| {
            if !r.stopped {
                let _ = r.child.kill();
                let _ = r.child.wait();
                own.ends(r.asked, false);
            }
            r.stopped
        });
        if let Some(old) = old {
            self.retire(old);
            if let Some(r) = self.retiring.last_mut() {
                r.stopped = true;
            }
        }
        #[cfg(unix)]
        if !sockets.is_empty() && !self.retiring.is_empty() {
            self.closing = sockets;
        }
    }

    /// Waits for the builds that were stopped with nothing in their place, by
    /// which the port is still held: `--grace` at most.
    fn wait_for_stopped(&mut self) {
        while self.retiring.iter().any(|r| r.stopped) {
            self.write_state_if_asked();
            self.reap();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn shares_sockets(&self) -> bool {
        #[cfg(unix)]
        {
            // Set only when the sockets were bound ([`Dev::bind`]); they
            // may be closed for now ([`Dev::stop_serving`]).
            !self.listen.is_empty()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Starts `exe` and waits until it has started, or until it is not worth
    /// waiting for ([`Dev::not_worth_waiting`]).
    fn start(
        &mut self,
        exe: &Path,
        shared: bool,
        mut watcher: Option<&mut Watcher>,
    ) -> Result<Service, NotStarted> {
        let state_dir = self.project.root.join(".giong");
        self.starts += 1;
        self.newest = None;
        let mcp = mcp_socket(&state_dir, self.starts);
        let _ = fs::remove_file(&mcp);
        let program = runnable(exe, self.starts)?;
        let mut cmd = Process::new(&program);
        // The copy runs from another folder: the DLLs next to cargo's file
        // (and in deps/, as cargo run finds them) are found through PATH.
        #[cfg(windows)]
        if let Some(dir) = exe.parent() {
            let mut paths = vec![dir.to_path_buf(), dir.join("deps")];
            paths.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));
            if let Ok(path) = std::env::join_paths(paths) {
                cmd.env("PATH", path);
            }
        }
        cmd.args(&self.service_args)
            .env_remove(devctl::BACKGROUND_VAR)
            .current_dir(&self.project.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // .env, read again at each start: a change to it alone restarts.
        let env_file = dotenv::of_service(&self.settings, ".env");
        let set =
            |key: &str| std::env::var_os(key).is_some() || env_file.iter().any(|v| v.key == key);
        for v in &env_file {
            if std::env::var_os(&v.key).is_none() {
                cmd.env(&v.key, &v.value);
            }
        }
        if let Some(n) = &self.workers {
            cmd.env("WORKERS", n);
        } else if !self.prod_like && !set("WORKERS") {
            cmd.env("WORKERS", "2");
        }
        self.given_workers = cmd
            .get_envs()
            .find(|(key, _)| *key == "WORKERS")
            .and_then(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()))
            .or_else(|| std::env::var("WORKERS").ok());
        if !set("RUST_BACKTRACE") {
            cmd.env("RUST_BACKTRACE", "1");
        }
        // The addresses giong dev listens on, which may differ from .env's
        // (--listen, or loopback for 0.0.0.0): the service must bind these.
        if !self.addresses.is_empty() {
            cmd.env("LISTEN", texts(&self.addresses).join(","));
        }
        let mcp_on = !set("GIONG_MCP");
        if mcp_on {
            cmd.env("GIONG_MCP", format!("unix:{}", mcp.display()));
        }
        // Where to look for the new build once it runs without a ready
        // signal. Looked at before it starts: a port something else already
        // accepts on (a process left over, another service) answers whether
        // or not the new build binds it, so that proves nothing.
        let probes: Vec<SocketAddr> = if self.once || shared {
            Vec::new()
        } else {
            self.addresses.iter().map(|a| probe_address(*a)).collect()
        };
        let mut others = accepts(&probes);
        #[cfg(unix)]
        let (child, ready) = if shared {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair()
                .map_err(|e| start_failed(format!("a socket pair cannot be made: {e}")))?;
            let child = self.spawn_with_sockets(&mut cmd, &theirs)?;
            drop(theirs);
            (child, Some(ours))
        } else {
            let child = crate::leash::start(&mut cmd)
                .map_err(|e| start_failed(format!("{} cannot be started: {e}", exe.display())))?;
            (child, None)
        };
        #[cfg(not(unix))]
        let child = {
            let _ = shared;
            crate::leash::start(&mut cmd)
                .map_err(|e| start_failed(format!("{} cannot be started: {e}", exe.display())))?
        };
        let mut service = Service {
            pid: child.id(),
            child,
            mcp: if mcp_on { mcp } else { PathBuf::new() },
            tail: Arc::new(Mutex::new(VecDeque::new())),
            readers: Vec::new(),
            #[cfg(unix)]
            ready: None,
            #[cfg(unix)]
            binds: 0,
            #[cfg(unix)]
            stopped_accepting: false,
            started: None,
            program: program.clone(),
            fingerprint: None,
            main_panicked: Arc::new(AtomicBool::new(false)),
            spoke: Arc::new(AtomicBool::new(false)),
        };
        ends_with_us(Role::Starting, Some(service.pid));
        service.started = started(u64::from(service.pid));
        self.newest = Some(service.pid);
        self.tee(&mut service);
        #[cfg(unix)]
        if let Some(ours) = ready {
            service.binds = self.wait_ready(&mut service, &ours, watcher)?;
            service.ready = Some(ours);
            return Ok(service);
        }
        // Without a ready signal (Windows, a giong older than 1.5): the old
        // build was stopped first, so the port is free until the new one
        // binds it. With an address, the build has started when it accepts
        // a connection there; without one, or with --once (a program that
        // may never listen), alive a moment after its code began counts
        // ([`counts_from`]). While the port is `others`', the build cannot
        // bind it (it fails with the port in use, which names the holder)
        // unless it shares the port: alive at --ready-timeout counts.
        let spawned = Instant::now();
        let floor = spawned + ALIVE_AFTER_MAIN;
        let deadline = spawned + self.ready_timeout;
        let by_sign = probes.is_empty();
        let mut settle_until = others.then_some(deadline);
        let mut pause = SETTLE_AFTER_READY;
        let mut look_again = spawned + pause;
        // Something answered of which nothing says that it is the service.
        let mut unsure = false;
        loop {
            self.write_state_if_asked();
            if let Ok(Some(status)) = service.child.try_wait() {
                // With --once, a program that finishes its work at once and
                // succeeds is a run like any other.
                if self.once && status.success() {
                    break;
                }
                return Err(self.exited_finding(&service, Some(status)).into());
            }
            let now = Instant::now();
            // A main thread that panicked ends the process: wait for that
            // (the backtrace can take a while on Windows) instead of calling
            // a program that is still printing it started.
            let panicked = service.main_panicked.load(Ordering::Relaxed);
            // What answers may be gone a moment later: another giong dev
            // that only looks whether the port is free listens there
            // ([`look_at`]). So it has to answer still when it is to count,
            // and the port is not lost for good because others had it once.
            let look = match settle_until {
                None => !by_sign,
                Some(_) if others => now >= look_again,
                Some(t) => unsure && now >= t,
            };
            if look {
                pause = if others {
                    pause * 2
                } else {
                    SETTLE_AFTER_READY
                };
                look_again = now + pause;
                match answer(&probes, service.pid) {
                    None => (others, unsure, settle_until) = (false, false, None),
                    // Until the service binds the port is free to the one of
                    // another giong dev: this one is to find it in use then.
                    Some(Answer::AnotherGiongDevs) => {
                        (others, unsure, settle_until) = (true, false, Some(deadline));
                    }
                    Some(Answer::Unknown) if others => {}
                    Some(_) if unsure => unsure = false,
                    Some(whose) => {
                        // A main-thread panic it printed before this was
                        // caught (it would have ended the process, not let
                        // it accept); one printed from here on still counts.
                        service.main_panicked.store(false, Ordering::Relaxed);
                        // A build that binds and then fails in its start-up
                        // must not count as started either.
                        let settled = floor.max(Instant::now() + SETTLE_AFTER_READY);
                        let unknown = whose == Answer::Unknown;
                        (others, unsure, settle_until) = (false, unknown, Some(settled));
                    }
                }
            }
            let settled = settle_until.is_some_and(|t| now >= t);
            if settled && !panicked {
                break;
            }
            // One that accepts is up in a moment, and may have requests.
            let comes_up = settle_until.is_some() && !others && !panicked;
            if !comes_up && self.not_worth_waiting(spawned, watcher.as_deref_mut()) {
                end_start(&mut service);
                return Err(NotStarted::GivenUp);
            }
            if panicked && now > deadline {
                // Still up at --ready-timeout, and it would have started
                // without the panic: it caught it (its panic line can reach
                // us after it accepts, on a busy Windows machine).
                if settled {
                    break;
                }
                let _ = service.child.kill();
                let status = service.child.wait().ok();
                return Err(self.exited_finding(&service, status).into());
            }
            if settle_until.is_none() && by_sign {
                let sign = service.spoke.load(Ordering::Relaxed)
                    || (!service.mcp.as_os_str().is_empty() && service.mcp.exists());
                settle_until = counts_from(spawned, now, sign, MAIN_WAIT.min(self.ready_timeout));
            } else if settle_until.is_none() && now > deadline {
                let _ = service.child.kill();
                let _ = service.child.wait();
                return Err(self.not_ready(&service, &self.addresses).into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(service)
    }

    /// Whether a start that began at `since` is not worth waiting for any
    /// more: `giong dev stop` or the key `q` asked, or it takes long and a file
    /// was saved. A
    /// build that hangs in its start-up kept the save that mends it, and the
    /// stop, waiting for all of `--ready-timeout`.
    fn not_worth_waiting(&self, since: Instant, watcher: Option<&mut Watcher>) -> bool {
        // 2^12 s is past the longest `--ready-timeout`.
        let long = START_MAY_TAKE * (1 << self.given_up.min(12));
        self.quits()
            || state::asked(&state::dir(&self.project.root).join(STOP_FILE))
            || (since.elapsed() >= long && watcher.is_some_and(|w| w.saved_since(false)))
    }

    /// A new build that did not bind `addrs` within `--ready-timeout`.
    fn not_ready(&self, service: &Service, addrs: &[SocketAddr]) -> Finding {
        let addrs: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
        Finding::new(
            Code::SERVICE_NOT_READY,
            Severity::Error,
            format!(
                "the new build did not bind {} within {} s",
                addrs.join(" or "),
                self.ready_timeout.as_secs()
            ),
        )
        .detail(tail_text(&tail_streams(service)))
        .fix(
            "check that the service binds exactly the LISTEN address (giong dev hands \
             that socket over), and that it starts within --ready-timeout",
        )
    }

    /// Spawns with the listening sockets and the ready socket open in the
    /// child: they are made inheritable for the spawn only, while no
    /// other thread starts a program that would take them.
    #[cfg(unix)]
    fn spawn_with_sockets(
        &self,
        cmd: &mut Process,
        theirs: &std::os::unix::net::UnixStream,
    ) -> Result<Child, Finding> {
        use std::os::fd::AsRawFd;
        let listen: Vec<String> = self
            .listeners
            .iter()
            .zip(&self.listen)
            .map(|(s, a)| format!("{}={a}", s.as_raw_fd()))
            .collect();
        cmd.env("GIONG_DEV_LISTEN", listen.join(","))
            .env("GIONG_DEV_PARENT", std::process::id().to_string())
            .env("GIONG_DEV_READY", theirs.as_raw_fd().to_string());
        let inheritable = |on: bool| -> std::io::Result<()> {
            use std::os::fd::AsFd;
            for s in &self.listeners {
                crate::devsock::set_inheritable(s.as_fd(), on)?;
            }
            crate::devsock::set_inheritable(theirs.as_fd(), on)
        };
        let _alone = crate::leash::starts_alone();
        inheritable(true)
            .map_err(|e| start_failed(format!("the sockets cannot be handed down: {e}")))?;
        let spawned = cmd.spawn();
        let _ = inheritable(false);
        spawned.map_err(|e| start_failed(format!("the service cannot be started: {e}")))
    }

    /// Waits for the new build's first ready byte, then until each of its
    /// listeners is asked for connections, or a moment more (an older giong
    /// does not say so): a build that binds and then fails in its start-up
    /// must not replace the running one. At that first byte the running build
    /// is asked to stop taking connections, so that every new one goes to the
    /// new build (giong dev never serves code older than the files once newer
    /// code accepts); it keeps finishing what it took. Gives the number of
    /// binds seen. Given up as [`Dev::not_worth_waiting`] says.
    #[cfg(unix)]
    fn wait_ready(
        &mut self,
        service: &mut Service,
        ours: &std::os::unix::net::UnixStream,
        mut watcher: Option<&mut Watcher>,
    ) -> Result<usize, NotStarted> {
        let _ = ours.set_read_timeout(Some(Duration::from_millis(10)));
        let spawned = Instant::now();
        let deadline = spawned + self.ready_timeout;
        let (mut first_bind, mut last_sign) = (None::<Instant>, spawned);
        let (mut binds, mut accepting) = (0, 0);
        let mut buf = [0u8; 64];
        loop {
            self.write_state_if_asked();
            // 0: every copy of the other end is closed (it exited).
            let n = (&*ours).read(&mut buf).unwrap_or(0);
            let count = |sign: u8| buf[..n].iter().filter(|b| **b == sign).count();
            binds += count(b'\n');
            accepting += count(b'a');
            if n > 0 {
                last_sign = Instant::now();
            }
            if binds > 0 && first_bind.is_none() {
                // As in `start`: a main-thread panic before the first bind
                // was caught, one after it still counts.
                service.main_panicked.store(false, Ordering::Relaxed);
                first_bind = Some(Instant::now());
                if let Some(old) = self.current.as_mut() {
                    Self::stop_accepting(old);
                }
            }
            if let Ok(Some(status)) = service.child.try_wait() {
                if self.once && status.success() {
                    return Ok(binds);
                }
                return Err(self.exited_finding(service, Some(status)).into());
            }
            let settled = first_bind.is_some_and(|bound| {
                bound.elapsed() >= SETTLE_AFTER_READY
                    || (accepting >= binds && last_sign.elapsed() >= SETTLE_ACCEPTING)
            });
            let panicked = service.main_panicked.load(Ordering::Relaxed);
            if settled && !panicked {
                return Ok(binds);
            }
            // One that has bound is up in a moment, and takes the requests
            // of clients already: its end would cut them.
            let comes_up = first_bind.is_some() && !panicked;
            if !comes_up && self.not_worth_waiting(spawned, watcher.as_deref_mut()) {
                end_start(service);
                return Err(NotStarted::GivenUp);
            }
            if Instant::now() > deadline {
                // Bound, and still up after a main-thread panic: it caught it.
                if settled {
                    return Ok(binds);
                }
                let _ = service.child.kill();
                let _ = service.child.wait();
                return Err(self.not_ready(service, &self.listen).into());
            }
        }
    }

    /// Asks a build to stop taking connections from the shared queue, and
    /// waits until its listeners say they hold none (or a second passes): a
    /// connection it took after that would be closed by its shutdown.
    #[cfg(unix)]
    fn stop_accepting(service: &mut Service) {
        if service.stopped_accepting {
            return;
        }
        service.stopped_accepting = true;
        let Some(ready) = &service.ready else {
            return;
        };
        if (&*ready).write_all(b"s").is_err() {
            return;
        }
        let _ = ready.set_read_timeout(Some(Duration::from_millis(20)));
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut drained = 0;
        let mut last = Instant::now();
        let mut buf = [0u8; 64];
        while Instant::now() < deadline {
            match (&*ready).read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    service.binds += buf[..n].iter().filter(|b| **b == b'\n').count();
                    let d = buf[..n].iter().filter(|b| **b == b'd').count();
                    if d > 0 {
                        drained += d;
                        last = Instant::now();
                    }
                }
                Err(_) => {}
            }
            // Every bind answered, or quiet for a while after some did (a
            // listener that was dropped, or never accepted, holds nothing
            // and does not answer).
            if drained >= service.binds
                || (drained > 0 && last.elapsed() > Duration::from_millis(150))
            {
                return;
            }
            if let Ok(Some(_)) = service.child.try_wait() {
                return;
            }
        }
    }

    /// Copies the service's output to the terminal (unless `--json`) and to
    /// the log, keeping its last lines.
    fn tee(&self, service: &mut Service) {
        let streams: [(Option<Box<dyn Read + Send>>, bool); 2] = [
            (
                service
                    .child
                    .stdout
                    .take()
                    .map(|s| Box::new(s) as Box<dyn Read + Send>),
                false,
            ),
            (
                service
                    .child
                    .stderr
                    .take()
                    .map(|s| Box::new(s) as Box<dyn Read + Send>),
                true,
            ),
        ];
        for (stream, is_err) in streams {
            let Some(stream) = stream else { continue };
            let log = Arc::clone(&self.log);
            let tail = Arc::clone(&service.tail);
            let recent = Arc::clone(&self.recent_errors);
            let root = self.project.root.clone();
            let pid = service.pid;
            let screen = (!self.json).then(|| Arc::clone(&self.screen));
            let mut echo = Echo::new(&root, &service.mcp);
            let main_panicked = Arc::clone(&service.main_panicked);
            let spoke = Arc::clone(&service.spoke);
            let reader = Reader::of(stream, move |mut reader| {
                let mut line = Vec::new();
                let mut scan = PanicScan::default();
                let show = |lines: Vec<u8>| {
                    if let Some(screen) = &screen {
                        for line in lines.split_inclusive(|b| *b == b'\n') {
                            screen.service(is_err, line);
                        }
                    }
                };
                // What was read last was not the end of its line.
                let mut inside = false;
                loop {
                    line.clear();
                    let mut piece = (&mut reader).take(LINE_READ as u64);
                    match piece.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => {
                            show(echo.rest());
                            break;
                        }
                        Ok(_) => {}
                    }
                    let more = line.len() == LINE_READ && !line.ends_with(b"\n");
                    if !more && !line.ends_with(b"\n") {
                        line.push(b'\n');
                    }
                    spoke.store(true, Ordering::Relaxed);
                    if let Ok(mut f) = log.lock() {
                        f.write_line(&line);
                    }
                    // The start of a line says what it is.
                    if std::mem::replace(&mut inside, more) {
                        show(std::mem::take(&mut line));
                        continue;
                    }
                    show(echo.line(&line));
                    let mut text = String::from_utf8_lossy(&line).trim_end().to_string();
                    // Not one of the service's last words either.
                    if echo.is_own(&text) {
                        continue;
                    }
                    // `thread 'main' panicked at`, or `thread 'main' (id)
                    // panicked at` from newer Rust.
                    if text.starts_with("thread 'main' ") && text.contains(" panicked at ") {
                        main_panicked.store(true, Ordering::Relaxed);
                    }
                    match scan.feed(&text, &root) {
                        Some(PanicLine::Panic(message, place)) => {
                            if let Ok(mut r) = recent.lock() {
                                r.panicked(RuntimeError {
                                    pid,
                                    at: unix_ms(),
                                    message,
                                    place,
                                    ..RuntimeError::default()
                                });
                            }
                        }
                        Some(PanicLine::Answered(mut request)) => {
                            request.pid = pid;
                            request.at = unix_ms();
                            if let Ok(mut r) = recent.lock() {
                                r.answered(request);
                            }
                        }
                        Some(PanicLine::Failed(mut request)) => {
                            request.pid = pid;
                            request.at = unix_ms();
                            if let Ok(mut r) = recent.lock() {
                                r.push(request);
                            }
                        }
                        None => {}
                    }
                    if text.len() > LINE_KEPT {
                        let end = (0..=LINE_KEPT).rev().find(|i| text.is_char_boundary(*i));
                        text.truncate(end.unwrap_or(0));
                        text.shrink_to_fit();
                    }
                    if let Ok(mut t) = tail.lock() {
                        if t.len() == TAIL_RAW {
                            t.pop_front();
                        }
                        t.push_back((text, is_err));
                    }
                }
            });
            service.readers.push(reader);
        }
    }

    /// The old build gets SIGTERM and `--grace` to finish.
    #[cfg_attr(not(unix), allow(unused_mut))]
    fn retire(&mut self, mut old: Service) {
        #[cfg(unix)]
        Self::stop_accepting(&mut old);
        let asked = self.own.asked_to_end();
        terminate(&old.child);
        let _ = fs::remove_file(&old.mcp);
        self.retiring.push(Retiring {
            child: old.child,
            started: old.started,
            program: old.program,
            kill_at: Instant::now() + self.grace,
            asked,
            stopped: false,
        });
    }

    /// Stops a build and waits for it (no shared sockets: the port must be
    /// free before the next one binds it).
    fn stop_now(&mut self, old: Service) {
        terminate(&old.child);
        self.wait_for_exit(old);
    }

    /// Waits for a build that was asked to end, `--grace` at most.
    fn wait_for_exit(&mut self, mut old: Service) {
        let until = Instant::now() + self.grace;
        loop {
            if let Ok(Some(_)) = old.child.try_wait() {
                break;
            }
            if Instant::now() > until {
                let _ = old.child.kill();
                let _ = old.child.wait();
                break;
            }
            // The next build waits for the port: look often.
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = fs::remove_file(&old.mcp);
    }

    /// Whether `file`, as the compiler names it, is code of the package that
    /// serves: its build script may compile before its dependencies do.
    fn is_own_code(&self, file: &str) -> bool {
        let path = self.project.root.join(file);
        let own = self
            .project
            .packages()
            .find(|p| p["name"] == self.package.as_str())
            .and_then(|p| {
                Some(
                    Path::new(p["manifest_path"].as_str()?)
                        .parent()?
                        .to_path_buf(),
                )
            });
        path.extension().is_some_and(|e| e == "rs")
            && path.file_name().is_some_and(|n| n != "build.rs")
            && own.is_some()
            && path.parent().and_then(crate::project::find_manifest_dir) == own
    }

    /// Old builds that finished, or ran out of grace.
    fn reap(&mut self) {
        let now = Instant::now();
        let own = &mut self.own;
        self.retiring.retain_mut(|r| {
            let mut lives = matches!(r.child.try_wait(), Ok(None));
            if lives && now >= r.kill_at {
                let _ = r.child.kill();
                let _ = r.child.wait();
                lives = false;
            }
            own.ends(r.asked, lives);
            lives
        });
        // The last other holder of these is gone: this closes the port.
        #[cfg(unix)]
        if !self.retiring.iter().any(|r| r.stopped) {
            self.closing.clear();
        }
    }

    /// The running build exited by itself.
    fn check_current(&mut self) {
        let exited = match self.current.as_mut().map(|s| s.child.try_wait()) {
            Some(Ok(Some(status))) => Some(status),
            _ => None,
        };
        if let Some(status) = exited {
            self.own.ended();
            let service = self.current.take().expect("checked");
            self.service_ended(&service, Some(status));
        }
    }

    fn service_ended(&mut self, service: &Service, status: Option<ExitStatus>) {
        let _ = fs::remove_file(&service.mcp);
        if self.once {
            // giong dev ends next, and its output threads with it.
            read_to_the_end(&service.readers);
            if status.is_some_and(|s| s.success()) {
                self.say(
                    "exited",
                    "the service exited (status 0)".into(),
                    json!({"pid": service.pid, "code": 0}),
                );
                return;
            }
            let finding = self.exited_finding(service, status);
            self.say(
                "exited",
                finding.title.clone(),
                json!({"pid": service.pid, "code": status.and_then(|s| s.code()), "finding": finding.to_json()}),
            );
            self.report.push(finding);
            return;
        }
        let finding = if status.is_some_and(|s| s.success()) {
            // Not an error of the session's report, but nothing serves.
            exited_by_itself(service)
        } else {
            let f = self.exited_finding(service, status);
            self.report.push(f.clone());
            f
        };
        let fields = json!({"pid": service.pid, "code": status.and_then(|s| s.code()), "finding": finding.to_json()});
        self.fail("exited", "exited", finding, fields, None);
    }

    fn exited_finding(&self, service: &Service, status: Option<ExitStatus>) -> Finding {
        let how = match status {
            Some(s) => describe_status(s),
            None => "for an unknown reason".to_string(),
        };
        let said = tail_streams(service);
        let tail = tail_text(&said);
        let lines = said_last(&said);
        let by_panic = status.map_or(true, |s| {
            ended_by_panic(s, &lines, || panics_abort(&self.project.root))
        });
        let panicked = ending_panic(&lines, self.starting, by_panic);
        let panic = panic_of(panicked, &self.project.root);
        let place = |f: Finding| match &panic {
            Some(p) => f.at(p.file.clone(), p.line, p.column),
            None => f,
        };
        if says_port_in_use(&tail) {
            let port = self.addresses.first().map(|a| a.port());
            let ours = port
                .and_then(devctl::port_owner)
                .is_some_and(|(pid, _)| pid == std::process::id());
            let owner = if ours {
                // The socket giong dev hands down: the service bound the
                // address another way.
                Some(format!(
                    "giong dev holds {} for the service and hands the socket down: bind exactly \
                     LISTEN with giong::net::TcpListener (giong 1.5 or later, or giong-web's \
                     serve), not std::net or another runtime's listener",
                    self.addresses
                        .iter()
                        .map(|a| a.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            } else {
                port.and_then(devctl::port_owner_fix)
            };
            return place(Finding::new(
                Code::PORT_IN_USE,
                Severity::Error,
                format!("the service stopped {how}: its port is in use"),
            ))
            .detail(tail)
            .fix(owner.unwrap_or_else(|| {
                "another program listens on the service's port (a service started by hand?): \
                 stop it, or set another LISTEN in .env, then save"
                    .to_string()
            }));
        }
        // An error of giong with a code of its own says more than "the
        // service stopped": its code, message and fix, as for a port in use
        // above. `failure.stage` still says when it stopped.
        let coded = why::ended_with(
            &lines,
            &self.bin,
            status.and_then(|s| s.code()),
            panic_message(panicked).map(|(m, _)| m).as_deref(),
        );
        if let Some(e) = coded {
            let title = if panic.is_some() {
                format!("the service panicked: {}", e.message)
            } else {
                format!("the service stopped {how}: {}", e.message)
            };
            let fix =
                server_fix(&format!("{}: {}", e.code(), e.message)).unwrap_or_else(|| e.fix());
            let finding = Finding::new(e.code(), Severity::Error, title)
                .detail(tail)
                .fix(fix);
            return match e.place().filter(|_| panic.is_none()) {
                Some((file, line)) => finding.at(self.path_from_root(file), line, 1),
                None => place(finding),
            };
        }
        let said = why::said_as_it_failed(&lines, &self.bin, status.and_then(|s| s.code()))
            .filter(|_| self.starting);
        let title = match (&panic, &said) {
            (Some(p), _) => format!("the service panicked: {}", p.message),
            (None, Some(said)) => {
                let said = why::clip(said, why::MESSAGE);
                format!("the service stopped {how}: {said}")
            }
            (None, None) => format!("the service stopped {how}"),
        };
        // A variable is named by the message that ended the service, not by
        // any line before it.
        let cause = panic.as_ref().map(|p| p.message.clone()).or(said);
        let fix = exit_fix(&tail, cause.as_deref(), &self.log_path);
        place(Finding::new(Code::SERVICE_EXITED, Severity::Error, title))
            .detail(tail)
            .fix(fix)
    }

    /// A file that the service names from its own package, as other places
    /// are given: relative to the root of the workspace. One that is not in
    /// the package stays as the service said it.
    fn path_from_root(&self, file: String) -> String {
        let path = self.package_dir.join(&file);
        if !path.is_file() {
            return file;
        }
        let shown = path.strip_prefix(&self.project.root).unwrap_or(&path);
        shown.display().to_string()
    }

    fn build_json(&self) -> Value {
        json!({
            "state": if self.build.state.is_empty() { Value::Null } else { json!(self.build.state) },
            "started_at": self.build.started_at,
            "finished_at": self.build.finished_at,
            "took_ms": self.build.took_ms,
            "errors": self.build.errors,
            "warnings": self.build.warnings,
            "error": self.build.error,
            "build_sandbox": self.sandbox.switch.to_json(),
        })
    }

    /// The recent runtime errors of the build that serves, oldest first.
    /// When none serves, those of the last one that was started, served or
    /// not: they tell why, and the ones before it were fixed or replaced.
    fn recent_errors_json(&self) -> Value {
        let of = self.current.as_ref().map(|s| s.pid).or(self.newest);
        let Ok(mut recent) = self.recent_errors.lock() else {
            return json!([]);
        };
        recent.changed = false;
        Value::Array(
            recent
                .errors
                .iter()
                .filter(|e| of == Some(e.pid))
                .map(RuntimeError::to_json)
                .collect(),
        )
    }

    /// Runtime errors came since `.giong/dev.json` was written: written again.
    fn write_state_on_errors(&self) {
        let changed = self.recent_errors.lock().is_ok_and(|r| r.changed);
        if changed {
            self.write_state();
        }
    }

    /// Reads what [`Dev::write_state`] puts back.
    fn keep_databases(&mut self) {
        self.kept_at = Instant::now();
        let packages = self.project.package_dirs();
        self.kept.read(&self.project.root, &packages);
    }

    /// A command found no `dev.json` and asks for it ([`STATE_FILE`]).
    fn write_state_if_asked(&self) {
        let request = state::dir(&self.project.root).join(STATE_FILE);
        if state::take(&request) {
            self.write_state();
        }
    }

    /// `.giong/dev.json`, replaced in one step (written aside, then renamed),
    /// after the log and what `giong db up` left where those are gone: `git
    /// clean -fdx` deletes the whole `.giong` of a runner. Without a `.giong`
    /// nothing is written ([`devctl::ask_for_state`] says why).
    fn write_state(&self) {
        let dir = state::dir(&self.project.root);
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.put_back();
        drop(log);
        self.kept.put_back(&self.project.root);
        let current = self.current.as_ref();
        ends_with_us(Role::Serving, current.map(|s| s.pid));
        // Whatever ends this runner, the next one waits for these.
        let services: Vec<Value> = current
            .map(|s| (s.pid, &s.started, &s.program))
            .into_iter()
            .chain(
                self.retiring
                    .iter()
                    .map(|r| (r.child.id(), &r.started, &r.program)),
            )
            .map(|(pid, started, program)| {
                json!({"pid": pid, "started": started, "program": program.display().to_string()})
            })
            .collect();
        let mut doc = json!({
            "pid": std::process::id(),
            "pid_started": own_start(),
            "service_pid": current.map(|s| s.pid),
            "service_started": current.and_then(|s| s.started.clone()),
            // The build that serves and the ones still at their last requests.
            "services": services,
            "exe": self.exe.as_ref().map(|p| p.display().to_string()),
            "started_at": self.started_at,
            "mcp_socket": current
                .filter(|s| !s.mcp.as_os_str().is_empty())
                .map(|s| s.mcp.display().to_string()),
            "mcp_token": Value::Null,
            "listen": texts(&self.listen),
            "addresses": texts(&self.addresses),
            // What it was asked to serve, for a second `giong dev
            // --background` that asks for something else.
            "package": self.package,
            "bin": self.bin,
            "release": self.release,
            "workers": self.given_workers,
            "asked": {"args": self.service_args, "prod_like": self.prod_like, "lan": self.lan},
            "background": self.background,
            "log": self.log_path.display().to_string(),
            "restarts": self.restarts,
            "build": self.build_json(),
            "failure": self.failure.as_ref().map(Failed::to_json),
            "alarms": self.alarms_json(),
            "starting": self.starting || self.restart_wanted,
            "synced_at": self.synced_at,
            "own_files": self.own.named().iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "once": self.once,
            "recent_errors": self.recent_errors_json(),
            "warnings": {"count": self.build.warnings, "first": self.warnings},
            // `--warm` (null without): state, step, took_ms.
            "warm": self.warm.as_ref().map(warm::Warm::to_json),
        });
        // That it is there tells `giong db` that its requests are taken. With
        // `--once` none is: the service runs one time.
        if !self.once {
            doc["restart_taken_at"] = json!(self.restart_taken_at);
        }
        let _ = state::replace(&dir.join("dev.json"), format!("{doc:#}\n").as_bytes());
    }

    /// What was refused in builds before this one, as warnings: the service
    /// may well serve. Without those that [`Dev::failure`] tells.
    fn alarms_json(&self) -> Vec<Value> {
        let told = |a: &&Finding| {
            let failure = self.failure.as_ref().map(|f| &f.finding);
            // A long one is cut there.
            let begins: String = a.title.chars().take(100).collect();
            let named = |f: &Finding| f.title == a.title || f.detail.contains(&begins);
            let last = self.last_alarms.iter().find(|l| l.title == a.title);
            // An earlier build may have been refused more than the last.
            !(failure.is_some_and(named) && last.is_some_and(|l| buildbox::has_all_calls(l, a)))
        };
        let earlier = |a: &Finding| {
            let title = format!("in an earlier build of this giong dev, {}", a.title);
            Finding::new(a.code, Severity::Warning, title)
                .detail(why::calls(&a.detail, ALARM_CALLS, why::MESSAGE))
                .fix(format!(
                    "{}; giong dev says this until it is stopped and started again",
                    a.fix
                ))
                .to_json()
        };
        self.alarms.iter().filter(told).map(earlier).collect()
    }

    /// Serves the dashboard on a thread of its own. Ports in use are a
    /// warning: the service runs without the page.
    fn start_dashboard(&mut self, port: u16) {
        match crate::dashboard::spawn(self.project.root.clone(), port) {
            Ok(url) => {
                self.say(
                    "dashboard",
                    format!("dashboard on {url}"),
                    json!({ "url": url }),
                );
            }
            Err(e) => {
                let last = port.saturating_add(9);
                let (code, what, fix) = if e.kind() == std::io::ErrorKind::AddrInUse {
                    (
                        Code::DASHBOARD_PORT_IN_USE,
                        format!("ports {port}-{last} are in use: running without the dashboard"),
                        "give another port with --ui-port, or stop what holds them",
                    )
                } else {
                    (
                        Code::DASHBOARD_FAILED,
                        format!("the dashboard cannot listen on 127.0.0.1:{port}: {e}"),
                        "give another port with --ui-port, or run giong dashboard on its own",
                    )
                };
                self.say(
                    "warning",
                    format!("{code}: {what}"),
                    json!({ "code": code.to_string() }),
                );
                self.report
                    .push(Finding::new(code, Severity::Warning, what).fix(fix));
            }
        }
    }

    /// One event: a line for people on stderr, or a JSON object on stdout.
    fn say(&self, event: &str, message: String, fields: Value) {
        if self.json {
            let mut doc = json!({"event": event, "message": message, "time": unix_ms()});
            if let (Some(d), Value::Object(f)) = (doc.as_object_mut(), fields) {
                d.extend(f);
            }
            let _ = writeln!(std::io::stdout().lock(), "{doc}");
        } else {
            // `failure`, or the finding of a program that --once ran.
            let failed = fields.get("failure").or(fields.get("finding")).is_some();
            self.screen.say(event, failed, &message);
        }
    }

    /// Whether the store is off, or inside the project: there it would be
    /// watched, and each of its writes would look like a change and build
    /// again (GIONG_HOME in the project, as in giong's own tests).
    fn store_unwanted(&self) -> bool {
        if store::turned_off() {
            return true;
        }
        let canonical = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        store::default_root()
            .is_some_and(|r| canonical(&r).starts_with(canonical(&self.project.root)))
    }

    /// Before a dev build whose dependencies changed (the first one too):
    /// takes the dependency builds another project already made, so cargo
    /// compiles only what is left (src/store.rs, `fill`). Release builds
    /// are always cargo's own.
    ///
    /// Gives what became of cargo when it could not write the `Cargo.lock` for
    /// that: the build, which would write it too, would fail for the same
    /// reason, was asked to end, or has to ask at the terminal.
    fn fill_from_store(
        &mut self,
        said: Option<build::Said>,
        terminal: Terminal,
    ) -> Option<build::Outcome> {
        if self.release || self.store_unwanted() {
            return None;
        }
        let workspace = self.project.workspace_root();
        let lock = fs::read(workspace.join("Cargo.lock")).ok();
        if lock.is_none() && self.lock_elsewhere || lock.is_some() && lock == self.filled_for {
            return None;
        }
        let store = store::Store::open().ok()?;
        let started = Instant::now();
        if lock.is_none() {
            let stop = state::dir(&self.project.root).join(STOP_FILE);
            let stops = || self.quits() || state::asked(&stop);
            let mut give_up = || {
                self.write_state_if_asked();
                stops()
            };
            let written = build::write_lock(&workspace, said, terminal, &mut give_up).ok()?;
            if !written.ok {
                // Not when it took too long: the build tries as well.
                let gone = written.given_up && !written.asks && !stops();
                return (!gone).then_some(written);
            }
            if !workspace.join("Cargo.lock").is_file() {
                self.lock_elsewhere = true;
                return None;
            }
        }
        let never = AtomicBool::new(false);
        let filled = store::fill_project(&store, &self.project.build_dir, &workspace, &never);
        self.filled_for = fs::read(workspace.join("Cargo.lock")).ok();
        let filled = filled.ok()?;
        if filled.units == 0 {
            return None;
        }
        let from = sources(&filled.from);
        self.say(
            "store",
            format!(
                "took {} dependency builds from {} in {} ms: cargo compiles only what is left (giong cache)",
                filled.units,
                from,
                started.elapsed().as_millis()
            ),
            json!({
                "filled_units": filled.units,
                "linked_files": filled.linked_files,
                "copied_bytes": filled.copied_bytes,
                "from": filled.from.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            }),
        );
        None
    }

    /// Shares the dependency builds of the build that now serves with the
    /// other projects on the machine, in the background (src/store.rs).
    fn start_store_pass(&mut self) {
        self.stop_store_pass();
        if self.store_unwanted() {
            return;
        }
        let profile = self
            .project
            .build_dir
            .join(if self.release { "release" } else { "debug" });
        let build_dir = self.project.build_dir.clone();
        let root = self.project.root.clone();
        let screen = (!self.json).then(|| Arc::clone(&self.screen));
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let leaving = self.cargo_leaving.take();
        let handle = std::thread::spawn(move || {
            // The pass gives up when it finds cargo's lock taken.
            while leaving.as_ref().is_some_and(|cargo| !cargo.is_finished()) {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            store_pass(&profile, &build_dir, &root, screen.as_deref(), &stop);
        });
        self.store_pass = Some((handle, cancel));
    }

    fn stop_store_pass(&mut self) {
        if let Some((handle, cancel)) = self.store_pass.take() {
            cancel.store(true, Ordering::Relaxed);
            let _ = handle.join();
        }
    }

    /// Stops everything it started and removes its state file.
    fn shutdown(&mut self) {
        // What is typed from here on is for the shell.
        if let Some(keys) = &self.keys {
            keys.pause(true);
        }
        if let Some(w) = self.warm.as_mut() {
            w.stop();
        }
        self.stop_store_pass();
        if let Some(s) = self.current.take() {
            self.stop_now(s);
        }
        for mut r in self.retiring.drain(..) {
            let _ = r.child.kill();
            let _ = r.child.wait();
        }
        // A program the service started before it bound its address has the
        // sockets too, and may still run: the port would stay taken, by a
        // queue nobody takes from.
        #[cfg(unix)]
        for s in self.listeners.drain(..) {
            use std::os::fd::AsFd;
            crate::devsock::close_port(s.as_fd());
        }
        // The reverse of the start: see there.
        devctl::unregister();
        let _ = fs::remove_file(self.project.root.join(".giong").join("dev.json"));
        if let Some(exe) = &self.exe {
            remove_copies(exe);
        }
        // The folder of the sockets that could not be in the project.
        #[cfg(unix)]
        let _ = fs::remove_dir(short_socket_dir());
        self.screen.end();
    }
}

/// The program to start for a build. On Windows a running program cannot be
/// removed or replaced, so cargo's next build of it fails ("failed to remove
/// file ... Access is denied") for as long as the service runs: each start
/// runs a copy instead ([`copy_to_run`]). Elsewhere a new build replaces the
/// file without touching the running process, which runs cargo's file itself.
fn runnable(exe: &Path, n: u64) -> Result<PathBuf, Finding> {
    if !cfg!(windows) {
        return Ok(exe.to_path_buf());
    }
    // Copies of earlier starts first (it removes the folder when empty).
    remove_copies(exe);
    let start = format!("{}-{n}", std::process::id());
    copy_to_run(exe, &start).map_err(|e| {
        start_failed(format!(
            "{} cannot be copied to {} to run it: {e}",
            exe.display(),
            copies_of(exe).0.display()
        ))
    })
}

/// Copies `exe` into a folder of this start's own, `giong-dev/<name>-<start>/`
/// next to cargo's file, together with its symbols: the linker writes only the
/// name of the `.pdb` into the program, and Windows looks for that beside it.
/// Without it a panic of the service prints `stack backtrace:` and not one
/// frame. The symbols cannot be left where cargo wrote them and be named to
/// the service, since a program that has read them keeps the file, and the
/// next build could not write it.
fn copy_to_run(exe: &Path, start: &str) -> std::io::Result<PathBuf> {
    let (dir, name) = copies_of(exe);
    let dir = dir.join(format!("{name}-{start}"));
    fs::create_dir_all(&dir)?;
    let copy = dir.join(exe.file_name().unwrap_or_default());
    let symbols = exe.with_file_name(format!("{}.pdb", name.replace('-', "_")));
    std::thread::scope(|s| {
        // In the time the program's own copy takes. Not every build has them
        // (`debug = false`, the GNU toolchain): then there are none to copy.
        s.spawn(|| {
            if let Some(file) = symbols.file_name() {
                let _ = fs::copy(&symbols, dir.join(file));
            }
        });
        fs::copy(exe, &copy)
    })?;
    Ok(copy)
}

/// The folder of the copies [`runnable`] makes of `exe`, and the name they
/// begin with.
fn copies_of(exe: &Path) -> (PathBuf, String) {
    let dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let name = exe.file_stem().unwrap_or_default();
    (dir.join("giong-dev"), name.to_string_lossy().into_owned())
}

/// The file a started build runs. On Linux the kernel's link to the very
/// file the process was started from, which stays that file even after
/// cargo writes a new one in its place; elsewhere the file it was started
/// from (on Windows a copy no build writes to).
fn running_binary(service: &Service) -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from(format!("/proc/{}/exe", service.pid))
    }
    #[cfg(not(target_os = "linux"))]
    {
        service.program.clone()
    }
}

/// What a file holds, in brief: its length and two 64-bit hashes of each
/// [`PART`] of its bytes. Not for an adversary, only to tell whether cargo
/// wrote the same binary again (a debug build is tens of MB: this reads it at
/// memory speed, where SHA-256 would take a tenth of a second).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    len: u64,
    parts: Vec<(u64, u64)>,
}

/// How much of a file one entry of a [`Fingerprint`] stands for.
const PART: usize = 64 << 10;

impl Fingerprint {
    /// Whether `file` holds the same bytes. It is read up to the first part
    /// that differs, since a save waits for the answer: the linker writes an
    /// ID made of the whole program near the start of the file, so another
    /// program is told by its first part, and only the same one is read to
    /// its end.
    fn is_of(&self, file: &mut impl Read) -> bool {
        let mut buf = vec![0u8; PART];
        let mut len = 0;
        for part in &self.parts {
            match next_part(file, &mut buf) {
                Ok((n, hashes)) if hashes == *part => len += n as u64,
                _ => return false,
            }
        }
        len == self.len
    }
}

fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; PART];
    let (mut len, mut parts) = (0, Vec::new());
    loop {
        let (n, hashes) = next_part(&mut f, &mut buf).ok()?;
        len += n as u64;
        parts.push(hashes);
        // The last part is the first that is not full, if only by being empty.
        if n < buf.len() {
            return Some(Fingerprint { len, parts });
        }
    }
}

/// The length and the hashes of the next part of `file`, as long as `buf`
/// unless the file ends in it.
fn next_part(file: &mut impl Read, buf: &mut [u8]) -> std::io::Result<(usize, (u64, u64))> {
    // Fill the buffer, so that words never straddle two reads.
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let (mut a, mut b) = (0x243f_6a88_85a3_08d3u64, 0x1319_8a2e_0370_7344u64);
    let mut words = buf[..filled].chunks_exact(8);
    for w in &mut words {
        let w = u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]);
        a = (a ^ w).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
        b = (b ^ w.rotate_left(32))
            .wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
            .rotate_left(31);
    }
    for (i, byte) in words.remainder().iter().enumerate() {
        a = (a ^ (u64::from(*byte) << (i * 8))).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        b = (b ^ u64::from(*byte)).wrapping_mul(0xc2b2_ae3d_27d4_eb4f);
    }
    Ok((filled, (a, b)))
}

/// Removes the copies [`runnable`] made of `exe` (Windows). One whose process
/// still runs cannot be removed and stays until the next call, with its
/// symbols.
fn remove_copies(exe: &Path) {
    if !cfg!(windows) {
        return;
    }
    let (dir, name) = copies_of(exe);
    for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
        if is_copy_of(&name, &entry.file_name().to_string_lossy()) {
            remove_copy(&entry.path(), exe);
        }
    }
    let _ = fs::remove_dir(&dir);
}

/// Removes one copy of `exe`: its folder, or the single file an older giong
/// made. The program goes first, since only it cannot be removed while it
/// runs.
fn remove_copy(copy: &Path, exe: &Path) {
    let program = copy.join(exe.file_name().unwrap_or_default());
    match fs::remove_file(&program) {
        Ok(()) => {}
        Err(_) if !program.exists() => {}
        Err(_) => return,
    }
    if fs::remove_file(copy).is_err() {
        let _ = fs::remove_dir_all(copy);
    }
}

/// Whether `entry` of `giong-dev/` is a copy [`runnable`] made of the binary
/// `name`: `<name>-<pid>-<n>`, or that with `.exe` from an older giong, and
/// not one of another binary whose name starts the same (`app` and
/// `app-worker`).
fn is_copy_of(name: &str, entry: &str) -> bool {
    let entry = entry.strip_suffix(".exe").unwrap_or(entry);
    let Some(rest) = entry
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('-'))
    else {
        return false;
    };
    let digits =
        |p: Option<&str>| p.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let mut parts = rest.split('-');
    digits(parts.next()) && digits(parts.next()) && parts.next().is_none()
}

/// Where the giong-mcp socket of the `n`th start goes: `.giong/` in the
/// project, unless that was deleted ([`devctl::ask_for_state`]) or the path is
/// longer than a Unix socket address holds (104 bytes on macOS, 108 on Linux,
/// counting the final NUL); then a folder of this process's own under /tmp,
/// readable by this user only.
pub(crate) fn mcp_socket(state_dir: &Path, n: u64) -> PathBuf {
    let local = state_dir.join(format!("mcp-{}-{n}.sock", std::process::id()));
    #[cfg(unix)]
    if local.as_os_str().len() > MAX_SOCKET_PATH || !state_dir.is_dir() {
        let dir = short_socket_dir();
        if private_dir(&dir) {
            return dir.join(format!("mcp-{n}.sock"));
        }
    }
    local
}

/// The longest socket path that fits everywhere (macOS: 103 bytes and a NUL).
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 100;

#[cfg(unix)]
fn short_socket_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/giong-dev-{}", std::process::id()))
}

/// Makes `dir` with mode 0700, or accepts it if it already is a folder of this
/// user with that mode (another user could have made it first, to read the
/// service's state).
#[cfg(unix)]
fn private_dir(dir: &Path) -> bool {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if fs::DirBuilder::new().mode(0o700).create(dir).is_ok() {
        return true;
    }
    fs::symlink_metadata(dir).is_ok_and(|d| {
        d.is_dir() && d.uid() == crate::unixproc::user() && d.permissions().mode() & 0o077 == 0
    })
}

fn start_failed(what: String) -> Finding {
    Finding::new(Code::SERVICE_EXITED, Severity::Error, what)
        .fix("check that the binary was built and can run on this machine")
}

/// When a build that may compile dependencies first says that it still runs,
/// and how often from then on.
const TELL_AFTER: Duration = Duration::from_secs(4);
const TELL_EVERY: Duration = Duration::from_secs(10);

/// What to say of a build that has run for `elapsed`, when it is time to say
/// something again: the first build of a project takes a minute or more, and
/// without a word it looks as if nothing happened. `told` counts what was said.
fn still_building(elapsed: Duration, told: &mut u32, compiled: usize) -> Option<String> {
    let first = *told == 0;
    if !tell_again(elapsed, told) {
        return None;
    }
    let crates = match compiled {
        0 => "no crate compiled yet".to_string(),
        1 => "1 crate compiled so far".to_string(),
        n => format!("{n} crates compiled so far"),
    };
    Some(if first {
        format!(
            "still building: the dependencies are compiled once, later builds take only what \
             changed ({crates})"
        )
    } else {
        format!("still building after {} s ({crates})", elapsed.as_secs())
    })
}

/// Whether it is time to say something again of what has run for `elapsed`, of
/// which `told` things were said: one line, however late it is asked.
fn tell_again(elapsed: Duration, told: &mut u32) -> bool {
    let due = elapsed >= TELL_AFTER + TELL_EVERY * *told;
    if due {
        *told = 1 + ((elapsed - TELL_AFTER).as_secs() / TELL_EVERY.as_secs()) as u32;
    }
    due
}

/// A service that returned from `main` (status 0) while giong dev watched.
fn exited_by_itself(service: &Service) -> Finding {
    Finding::new(
        Code::SERVICE_EXITED,
        Severity::Error,
        "the service exited by itself (status 0)",
    )
    .detail(tail_text(&tail_streams(service)))
    .fix(
        "a service returns from main only when something ends it (a shutdown signal, a loop \
         that finishes): save a file to start it again",
    )
}

/// What to do about a service that stopped, from its last lines and from
/// `cause`, the message that ended it: a missing database URL or a database
/// that does not answer is fixed by `giong db up`, and a variable that is not
/// set in `.env`, neither by a change to the code.
fn exit_fix(tail: &str, cause: Option<&str>, log: &Path) -> String {
    if let Some(fix) = server_fix(tail) {
        return fix;
    }
    match cause.and_then(why::variable_named) {
        Some((name, true)) => format!(
            "set {name} in .env, and name it in .env.example for whoever runs this next: giong \
             dev starts the service again when .env changes"
        ),
        Some((name, false)) => format!(
            "correct {name} in .env, or where giong env says it comes from: giong dev starts the \
             service again when .env changes"
        ),
        None => format!(
            "read its last lines (giong dev logs; all of them are in {}): a panic names the file \
             and line. Fix the code and save: giong dev builds and starts it again",
            log.display()
        ),
    }
}

/// The fix for a service that stopped for want of its database, when `text`
/// says so.
fn server_fix(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if let Some(key) = ["DATABASE_URL", "REDIS_URL"]
        .into_iter()
        .find(|k| text.contains(&format!("{k} is not set")))
    {
        return Some(format!(
            "the service needs {key}: giong db up starts the project's database and writes \
             {key} into .env (or set it there yourself); giong dev starts the service again \
             when .env changes"
        ));
    }
    if text.contains("GIONG-E3002")
        || lower.contains("connection refused")
        || lower.contains("cannot connect to")
    {
        return Some(
            "the service could not reach a server it needs as it started, such as its \
             database: giong db up starts the project's database (giong dev status lists \
             the containers giong started), and giong dev starts the service again when \
             .env changes, or at the next save"
                .to_string(),
        );
    }
    None
}

/// Whether a service's last lines say it could not bind its port.
fn says_port_in_use(tail: &str) -> bool {
    let t = tail.to_ascii_lowercase();
    // Unix (EADDRINUSE: os error 98 on Linux, 48 on macOS), Windows
    // (WSAEADDRINUSE, os error 10048), and the runtime's own error.
    t.contains("address already in use")
        || t.contains("addrinuse")
        || t.contains("os error 10048")
        || t.contains("only one usage of each socket address")
        // WSAEACCES, for a port that another program has on every address
        // or that Windows keeps, as an error is shown and as unwrap prints it.
        // A firewall that refuses a connection gives it too.
        || ((t.contains("os error 10013") || t.contains("code: 10013,"))
            && !t.contains("cannot connect to"))
}

fn watch_limit() -> Finding {
    Finding::new(
        Code::WATCH_LIMIT,
        Severity::Warning,
        format!("more than {} files to watch", watch::MAX_FILES),
    )
    .fix("move large data out of the project, or into a directory that .gitignore lists")
}

/// The last lines of a service that ended, of all that is kept of it.
fn tail_text(all: &[(String, bool)]) -> String {
    let lines: Vec<String> = all.iter().map(|(l, _)| l.clone()).collect();
    let trimmed = why::each_panic_once(&trim_backtraces(&lines, None));
    trimmed[trimmed.len().saturating_sub(TAIL)..]
        .join("\n")
        .trim_matches('\n')
        .to_string()
}

/// The lines that say why a service ended: what it wrote to stderr, or all
/// it wrote when no message is there (log lines do not count). stdout comes
/// through a pipe of its own, so a line printed there before the last words
/// can be read after them, or between a panic and its message.
fn said_last(all: &[(String, bool)]) -> Vec<String> {
    let message = |l: &str| !l.trim().is_empty() && !l.starts_with('{');
    let only_err = all.iter().any(|(l, is_err)| *is_err && message(l));
    all.iter()
        .filter(|(_, is_err)| *is_err || !only_err)
        .map(|(l, _)| l.clone())
        .collect()
}

/// How long to wait for more of the output of a service that ended: a program
/// that it started may hold it open for good.
const HELD_OPEN: Duration = Duration::from_millis(500);
/// And at most, while what it wrote is still being copied. A disk that others
/// keep busy can hold up one line of the log for longer than [`HELD_OPEN`].
const LAST_LINES: Duration = Duration::from_secs(5);

/// Waits until `readers` have read, shown and logged all that a service that
/// ended has written.
fn read_to_the_end(readers: &[Reader]) {
    let start = Instant::now();
    let mut waits_since = start;
    loop {
        let mut open = readers.iter().filter(|r| !r.thread.is_finished());
        let at_work = |r: &Reader| r.busy.load(Ordering::Relaxed);
        match open.next() {
            None => return,
            Some(first) if at_work(first) || open.any(at_work) => waits_since = Instant::now(),
            Some(_) => {}
        }
        if waits_since.elapsed() >= HELD_OPEN || start.elapsed() >= LAST_LINES {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The lines kept of a service that ended ([`TAIL_RAW`]), each with whether it
/// came on stderr, once all of them were read ([`read_to_the_end`]). Asked once
/// for all that is told of one end: where it gave up waiting, more may come.
/// Without the colours a logger may print: they go into findings and JSON.
fn tail_streams(service: &Service) -> Vec<(String, bool)> {
    read_to_the_end(&service.readers);
    service
        .tail
        .lock()
        .map(|t| {
            t.iter()
                .map(|(l, is_err)| (build::strip_ansi(l), *is_err))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a process that wrote `lines` ended as a panic ends one: with
/// status 101, or aborted by a panic. An allocation that failed, a stack that
/// overflowed and a C library abort as well, and may come long after a panic
/// that the service caught. A panic aborts only where it cannot unwind, which
/// the standard library says in a line of its own, or in a build in which each
/// one does (`always`).
fn ended_by_panic(status: ExitStatus, lines: &[String], always: impl Fn() -> bool) -> bool {
    #[cfg(unix)]
    let aborted = {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(libc::SIGABRT)
    };
    // STATUS_STACK_BUFFER_OVERRUN.
    #[cfg(not(unix))]
    let aborted = status.code() == Some(-1_073_740_791);
    status.code() == Some(101)
        || aborted && (lines.iter().any(|l| l.ends_with("panic. aborting.")) || always())
}

/// Whether a panic aborts the builds of the project at `root`, as one of its
/// profiles or the environment asks.
fn panics_abort(root: &Path) -> bool {
    let asked = |key: &str| std::env::var_os(key).is_some_and(|v| v == "abort");
    asked("CARGO_PROFILE_DEV_PANIC")
        || asked("CARGO_PROFILE_RELEASE_PANIC")
        || fs::read_to_string(root.join("Cargo.toml"))
            .is_ok_and(|text| crate::manifest::panics_abort(&text))
}

/// The lines from the panic that ended a service on; none when it did not
/// end on one ([`ended_by_panic`]): a panic in a thread or in a handler that
/// was caught did not.
///
/// While it starts, that is the first panic: what follows comes of it. One
/// that served has caught panics that did not end it (a handler's is a `500`
/// and the service goes on), so it is the last one.
fn ending_panic(lines: &[String], starting: bool, by_panic: bool) -> &[String] {
    if !by_panic {
        return &[];
    }
    if starting {
        return lines;
    }
    let panics = |l: &String| l.starts_with("thread ") && l.contains("panicked at ");
    // A thread that joins one that panicked and panics for it says nothing
    // of the cause, nor does the standard library's word that a panic cannot
    // unwind here.
    let echo = |i: usize| {
        lines[i..].iter().take(2).any(|l| {
            l.contains("Any { .. }")
                || l.contains("a scoped thread panicked")
                || l == "panic in a function that cannot unwind"
                || l == "panic in a destructor during cleanup"
        })
    };
    let at = (0..lines.len())
        .rev()
        .find(|i| panics(&lines[*i]) && !echo(*i))
        .or_else(|| lines.iter().rposition(panics));
    at.map_or(&[], |i| &lines[i..])
}

/// A panic in a service's output: its message and where it happened.
#[derive(Debug, PartialEq, Eq)]
struct Panic {
    message: String,
    file: String,
    line: u32,
    column: u32,
}

/// The first panic in `lines`: `thread 'x' panicked at src/main.rs:78:38:`
/// with the message on the next line (Rust 1.73 and later), or `panicked at
/// 'message', src/main.rs:78:38` (before). A file under `root` is given
/// relative to it, as `giong check` gives places.
fn panic_of(lines: &[String], root: &Path) -> Option<Panic> {
    let (message, place) = panic_message(lines)?;
    let (file, line, column) = place_of(place, root)?;
    Some(Panic {
        message: clip_message(&message),
        file,
        line,
        column,
    })
}

/// The message of the first panic in `lines`, whole, and its place as the
/// panic hook printed it.
fn panic_message(lines: &[String]) -> Option<(String, &str)> {
    let (i, rest) = lines.iter().enumerate().find_map(|(i, l)| {
        let at = l.find("panicked at ")?;
        l.starts_with("thread ")
            .then(|| (i, l[at + "panicked at ".len()..].trim_end()))
    })?;
    if let Some(quoted) = rest.strip_prefix('\'') {
        let (message, place) = quoted.rsplit_once("', ")?;
        Some((message.to_string(), place))
    } else {
        let place = rest.strip_suffix(':').unwrap_or(rest);
        let message = lines[i + 1..]
            .iter()
            .map(|l| l.trim())
            .take_while(|l| {
                !l.starts_with("note: ") && !is_backtrace(l) && !l.starts_with("thread ")
            })
            .find(|l| !l.is_empty())?;
        Some((message.to_string(), place))
    }
}

/// `src/main.rs:78:38` as file, line and column; a file under `root` is
/// given relative to it.
fn place_of(place: &str, root: &Path) -> Option<(String, u32, u32)> {
    let mut parts = place.rsplitn(3, ':');
    let column = parts.next()?.parse().ok()?;
    let line = parts.next()?.parse().ok()?;
    let file = parts.next()?;
    let file = Path::new(file)
        .strip_prefix(root)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| file.to_string());
    Some((file, line, column))
}

/// A panic's message, cut to 300 characters.
fn clip_message(message: &str) -> String {
    clip_to(message, 300)
}

/// `message` cut to `max` characters.
fn clip_to(message: &str, max: usize) -> String {
    if message.chars().count() > max {
        message.chars().take(max).collect::<String>() + "..."
    } else {
        message.to_string()
    }
}

/// How many of the last build's warnings `giong dev status` shows.
const FIRST_WARNINGS: usize = 5;
/// How many runtime errors `giong dev status` keeps (`recent_errors`).
const RECENT_ERRORS: usize = 5;

/// A request of the running service that went wrong, from its output: a
/// panic (its message, where it happened, and the request it answered when
/// giong-web's `Logger` said so), or a handler's error answered with a `5xx`
/// (the cause, which giong-web writes to the log and nowhere else).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RuntimeError {
    pid: u32,
    at: u64,
    panicked: bool,
    message: String,
    place: Option<(String, u32, u32)>,
    method: Option<String>,
    path: Option<String>,
    route: Option<String>,
    /// The status answered, and the code of the error in the answer.
    status: Option<u64>,
    code: Option<String>,
    request_id: Option<String>,
}

impl RuntimeError {
    fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "at": self.at,
            "kind": if self.panicked { "panic" } else { "error" },
            "message": self.message,
            "file": self.place.as_ref().map(|p| crate::report::portable(p.0.clone())),
            "line": self.place.as_ref().map(|p| p.1),
            "column": self.place.as_ref().map(|p| p.2),
            "method": self.method,
            "path": self.path,
            "route": self.route,
            "status": self.status,
            "code": self.code,
            "request_id": self.request_id,
        })
    }
}

/// The last [`RECENT_ERRORS`] runtime errors of the services, and whether
/// any came since `.giong/dev.json` was last written.
#[derive(Debug, Default)]
struct RecentErrors {
    errors: VecDeque<RuntimeError>,
    changed: bool,
}

impl RecentErrors {
    fn push(&mut self, e: RuntimeError) {
        if self.errors.len() == RECENT_ERRORS {
            self.errors.pop_front();
        }
        self.errors.push_back(e);
        self.changed = true;
    }

    /// A panic the hook reported: fills in the place of the request whose
    /// log line was read first, or is an error of its own. The hook writes
    /// to stderr and the log line goes to stdout, two pipes read by two
    /// threads, so the two arrive in either order.
    fn panicked(&mut self, panic: RuntimeError) {
        let found = self.errors.iter_mut().rev().find(|e| {
            e.pid == panic.pid
                && e.panicked
                && e.place.is_none()
                && (e.method.is_some() || e.path.is_some())
                && same_panic(&e.message, &panic.message)
        });
        match found {
            Some(e) => {
                e.place = panic.place;
                self.changed = true;
            }
            None => self.push(RuntimeError {
                panicked: true,
                ..panic
            }),
        }
    }

    /// A request's log line for a caught panic: fills in the request of
    /// the panic it is about (the panic hook printed that first, and its
    /// lines were read first), or is one of its own when the hook's lines
    /// were not seen, or not yet (see [`panicked`](Self::panicked)).
    fn answered(&mut self, request: RuntimeError) {
        let found = self.errors.iter_mut().rev().find(|e| {
            e.pid == request.pid
                && e.panicked
                && e.method.is_none()
                && e.path.is_none()
                && same_panic(&e.message, &request.message)
        });
        match found {
            Some(e) => {
                *e = RuntimeError {
                    at: e.at,
                    place: e.place.take(),
                    ..request
                };
                self.changed = true;
            }
            None => self.push(request),
        }
    }
}

/// Whether two messages are of one panic: the hook's is known by its first
/// line only, the log line has all of it (`assert_eq!` writes three lines).
fn same_panic(a: &str, b: &str) -> bool {
    let first = |m: &str| {
        m.trim_start()
            .lines()
            .next()
            .map(|l| l.trim_end().to_string())
    };
    first(a) == first(b)
}

/// Finds panics and requests answered with a `5xx` in one output stream of a
/// service, a line at a time.
#[derive(Debug, Default)]
struct PanicScan {
    /// `panicked at <place>:` seen, its message comes on the next line.
    pending: Option<Option<(String, u32, u32)>>,
}

/// What a line of a service's output says about an error.
#[derive(Debug, PartialEq, Eq)]
enum PanicLine {
    /// The panic hook's: message and place.
    Panic(String, Option<(String, u32, u32)>),
    /// giong-web's `Logger` line for the `500` of a caught panic.
    Answered(RuntimeError),
    /// giong-web's line for any other `5xx`: the `Logger`'s, or the one an
    /// app without a `Logger` writes to stderr so that no cause is lost.
    Failed(RuntimeError),
}

/// The longest cause of a `5xx` kept, in characters: a database's error
/// repeats the statement it is about.
const CAUSE: usize = 1000;

impl PanicScan {
    fn feed(&mut self, line: &str, root: &Path) -> Option<PanicLine> {
        let line = line.trim_end();
        if let Some(place) = self.pending.take() {
            let message = line.trim();
            if message.is_empty() {
                self.pending = Some(place);
                return None;
            }
            return Some(PanicLine::Panic(clip_message(message), place));
        }
        if line.starts_with("thread ") {
            let at = line.find("panicked at ")?;
            let rest = &line[at + "panicked at ".len()..];
            if let Some(quoted) = rest.strip_prefix('\'') {
                // Before Rust 1.73: panicked at 'message', src/main.rs:78:38
                let (message, place) = quoted.rsplit_once("', ")?;
                return Some(PanicLine::Panic(
                    clip_message(message),
                    place_of(place, root),
                ));
            }
            let place = rest.strip_suffix(':').unwrap_or(rest);
            self.pending = Some(place_of(place, root));
            return None;
        }
        // Every request's log line comes through here: only one that says it
        // failed is worth parsing.
        let json = line.trim_start();
        if !json.starts_with('{') || !json.contains("\"status\":5") {
            return None;
        }
        let v = giong_json::parse(json).ok()?;
        let status = v["status"].as_u64().filter(|s| (500..600).contains(s))?;
        // giong-web's own lines, not one the service writes about a request
        // it made to another.
        let event = v["event"].as_str();
        if v["level"] != "error" || !matches!(event, None | Some("request" | "error")) {
            return None;
        }
        let text = |v: &Value| v.as_str().map(String::from);
        let mut request = RuntimeError {
            method: Some(text(&v["method"])?),
            path: v["path"].as_str().map(clip_message),
            route: text(&v["route"]),
            status: Some(status),
            code: text(&v["error"]["code"]),
            request_id: text(&v["request_id"]),
            ..RuntimeError::default()
        };
        let cause = v["error"]["cause"].as_str();
        let panic = cause.and_then(|c| {
            ["the handler panicked", "a middleware panicked"]
                .iter()
                .find_map(|who| c.strip_prefix(who))
        });
        if let Some(message) = panic.filter(|_| v["error"]["code"] == "GIONG-E1210") {
            // What the hook prints for a payload that is not a string.
            let message = message.strip_prefix(": ").unwrap_or("Box<dyn Any>");
            request.panicked = true;
            request.message = clip_message(message);
            return Some(PanicLine::Answered(request));
        }
        request.message = match cause.or(v["error"]["detail"].as_str()) {
            Some(cause) => clip_to(&build::strip_ansi(cause), CAUSE),
            // A response the service made itself, not from an `Error`.
            None => format!("answered {status}, and its log line gives no cause"),
        };
        Some(PanicLine::Failed(request))
    }
}

/// Whether a line of a backtrace names a frame (`  12: api::main`).
pub(crate) fn is_frame(line: &str) -> bool {
    line.trim_start()
        .split_once(": ")
        .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Where the frame of the line before is (`at ./src/main.rs:78:38`).
pub(crate) fn frame_at(line: &str) -> Option<&str> {
    line.trim_start().strip_prefix("at ")
}

/// Whether a backtrace follows `line`: a panic writes it so, and anyhow with a
/// capital letter, below its error and the causes.
pub(crate) fn is_backtrace(line: &str) -> bool {
    line.trim().eq_ignore_ascii_case("stack backtrace:")
}

/// `lines` with each backtrace (`RUST_BACKTRACE=1`, which giong dev sets)
/// cut to the frames of the project's own code: those whose file is
/// relative (`at ./src/main.rs:78:38`) or under `root`. The standard
/// library's and the dependencies' frames, often a hundred lines a panic,
/// are counted in the backtrace's first line instead; `.giong/dev.log`
/// keeps them all. The access log comes through a pipe of its own, so lines
/// of it can be between two frames: they follow the backtrace.
pub(crate) fn trim_backtraces(lines: &[String], root: Option<&Path>) -> Vec<String> {
    let own = |path: &str| {
        !path.starts_with('/')
            && !path.starts_with('\\')
            && !path.get(1..3).is_some_and(|p| p == ":\\")
            || root.is_some_and(|r| Path::new(path).starts_with(r))
    };
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if !is_backtrace(&lines[i]) {
            out.push(lines[i].clone());
            i += 1;
            continue;
        }
        // Each frame with its place, which is on the line after it.
        let mut frames: Vec<(&String, Option<&String>)> = Vec::new();
        let mut between = Vec::new();
        let mut j = i + 1;
        loop {
            let logged = lines[j..].iter().take_while(|l| l.starts_with('{')).count();
            let Some(l) = lines.get(j + logged) else {
                break;
            };
            let ends = l.trim_start().starts_with("note: Some details are omitted");
            match frames.last_mut() {
                _ if ends => {}
                _ if is_frame(l) => frames.push((l, None)),
                Some((_, at @ None)) if frame_at(l).is_some() => *at = Some(l),
                _ => break,
            }
            between.extend_from_slice(&lines[j..j + logged]);
            j += logged + 1;
            if ends {
                break;
            }
        }
        let mut kept = Vec::new();
        let mut left_out = 0;
        for (frame, at) in frames {
            match at {
                Some(at) if frame_at(at).is_some_and(own) => {
                    kept.extend([frame.clone(), at.clone()]);
                }
                _ => left_out += 1,
            }
        }
        out.push(if left_out == 0 {
            lines[i].clone()
        } else {
            format!(
                "stack backtrace ({left_out} frames of the standard library and dependencies \
                 left out; .giong/dev.log has them):"
            )
        });
        out.extend(kept);
        out.extend(between);
        i = j;
    }
    out
}

#[cfg(unix)]
fn describe_status(s: ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (s.code(), s.signal()) {
        (Some(c), _) => format!("with status {c}"),
        (None, Some(9)) => "killed (SIGKILL; out of memory?)".into(),
        (None, Some(6)) => "on an abort (SIGABRT)".into(),
        (None, Some(11)) => "on a segmentation fault (SIGSEGV)".into(),
        (None, Some(sig)) => format!("on signal {sig}"),
        (None, None) => "for an unknown reason".into(),
    }
}

#[cfg(not(unix))]
fn describe_status(s: ExitStatus) -> String {
    match s.code() {
        Some(c) => format!("with status {c}"),
        None => "for an unknown reason".into(),
    }
}

/// Where to connect to reach a service that listens on `addr`: the
/// loopback address of its family for an unspecified one (`0.0.0.0` with
/// `--lan`), which cannot be connected to everywhere.
fn probe_address(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => std::net::Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, addr.port())
}

/// Whether something accepts connections on one of `addrs`. The connection
/// is closed at once: the service sees a client that sent nothing.
fn accepts(addrs: &[SocketAddr]) -> bool {
    addrs
        .iter()
        .any(|a| std::net::TcpStream::connect_timeout(a, Duration::from_millis(100)).is_ok())
}

/// Looks whether `addr` is free for a service that binds it by itself. A bind
/// alone does not tell on every system: Windows lets one of every address
/// succeed beside a service on loopback, and the other way round. So the look
/// is at loopback, where the clients go, and a service that answers counts.
fn look_at(addr: SocketAddr) -> std::io::Result<()> {
    let addr = probe_address(addr);
    if accepts(&[addr]) {
        return Err(std::io::ErrorKind::AddrInUse.into());
    }
    std::net::TcpListener::bind(addr).map(drop)
}

/// Whose answer it is where a start waits for its own service.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Answer {
    /// The process that was started listens there.
    Services,
    /// The service of another giong dev, or a giong dev that hands its socket
    /// down.
    AnotherGiongDevs,
    /// Nothing says: a process that the service started may listen, or one
    /// that is gone again.
    Unknown,
}

/// Looks whether something accepts connections on one of `addrs`, and whose
/// it is when `service` was started to listen there.
fn answer(addrs: &[SocketAddr], service: u32) -> Option<Answer> {
    if !accepts(addrs) {
        return None;
    }
    let me = u64::from(std::process::id());
    let of_giong = |pid: u32| {
        [Some(pid.into()), parent(pid.into())]
            .into_iter()
            .flatten()
            .any(|pid| {
                let name = program_name(pid);
                pid != me && name.is_some() && name == program_name(me)
            })
    };
    // Another one may have the same port of the other IP version: the service
    // listens then too.
    let (own, others): (Vec<_>, Vec<_>) = addrs
        .iter()
        .map(|a| devctl::listeners(a.port()))
        .partition(|pids| pids.contains(&service));
    Some(if others.into_iter().flatten().any(of_giong) {
        Answer::AnotherGiongDevs
    } else if own.is_empty() {
        Answer::Unknown
    } else {
        Answer::Services
    })
}

/// Whether something listens on `addr`, or held it a moment ago.
fn in_use(addr: SocketAddr) -> bool {
    std::net::TcpListener::bind(addr).is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
}

/// Whether a program can ask a person for something at the terminal this
/// process was started from. Not known on Windows.
fn has_terminal() -> bool {
    cfg!(not(unix)) || File::open("/dev/tty").is_ok()
}

/// Whether the terminal that `giong dev` was started from takes what a person
/// types for it, and not for a shell that has it in the background.
fn in_front() -> bool {
    #[cfg(unix)]
    {
        use crate::unixproc::{draws_in_foreground, in_foreground};
        ![in_foreground(), draws_in_foreground()].contains(&Some(false))
    }
    #[cfg(not(unix))]
    true
}

/// Names the process of the service that is told to end when `giong dev` is
/// (SIGTERM to it alone, as a script or an editor does; Ctrl-C reaches both).
/// Elsewhere than on Unix nothing is.
fn ends_with_us(role: Role, pid: Option<u32>) {
    #[cfg(unix)]
    crate::unixproc::ends_with_us(role as usize, pid);
    #[cfg(not(unix))]
    let _ = (role, pid);
}

/// Which process of the service: two run while a new build starts.
#[derive(Clone, Copy)]
enum Role {
    Serving,
    Starting,
}

/// SIGTERM on Unix (the service shuts down gracefully when it asked for
/// `shutdown_on_signals`); a kill elsewhere.
fn terminate(child: &Child) {
    end_process(u64::from(child.id()), false);
}

/// Ends a service whose start is not waited for any more.
fn end_start(service: &mut Service) {
    terminate(&service.child);
    let until = Instant::now() + START_LEAVES;
    while !matches!(service.child.try_wait(), Ok(Some(_)) | Err(_)) {
        if Instant::now() > until {
            let _ = service.child.kill();
            let _ = service.child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    ends_with_us(Role::Starting, None);
    let _ = fs::remove_file(&service.mcp);
}

/// Asks process `pid` to end (SIGTERM), or ends it (`now`); elsewhere than on
/// Unix both end it.
fn end_process(pid: u64, now: bool) {
    #[cfg(unix)]
    {
        let Ok(pid) = u32::try_from(pid) else {
            return;
        };
        if now {
            crate::unixproc::kill(pid);
        } else {
            crate::unixproc::terminate(pid);
        }
    }
    #[cfg(not(unix))]
    {
        // `Child::kill` needs `&mut`; taskkill does the same by pid.
        let _ = now;
        let _ = Process::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// When process `pid` started, as this system tells it, or `None` when it
/// does not run: the start time in clock ticks on Linux (`/proc/<pid>/stat`),
/// microseconds on macOS, `ps -o lstart=` elsewhere on Unix, the program's
/// name on Windows (it stands for a time that is not asked for). A pid from
/// `dev.json` is trusted only when this matches what was written with it: a
/// runner killed with SIGKILL, or a reboot, leaves the file behind, and its
/// pid may belong to another process later.
pub(crate) fn started(pid: u64) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Fields after the command name, which may hold spaces and ')'.
        let rest = &stat[stat.rfind(')')? + 1..];
        let mut fields = rest.split_whitespace();
        // state is field 3: a zombie (a runner that ended where nobody
        // reaps, as under docker without --init) does not run, nor does one
        // being reaped right now, which is X for a moment.
        if matches!(fields.next()?, "Z" | "X") {
            return None;
        }
        // starttime is field 22.
        fields.nth(18).map(String::from)
    }
    #[cfg(target_os = "macos")]
    {
        crate::unixproc::info(pid).map(|p| p.started)
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        ps_start(pid)
    }
    #[cfg(windows)]
    {
        crate::winproc::program_name(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// When `pid` started, as `ps` says it; `None` when it does not run.
#[cfg(all(unix, not(target_os = "linux")))]
fn ps_start(pid: u64) -> Option<String> {
    let out = Process::new("ps")
        // Separate -o options: after `=` the rest of an argument is the
        // column header, so `stat=,lstart=` would print stat alone.
        .args(["-o", "stat=", "-o", "lstart=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // A zombie does not run.
    let (stat, start) = text.split_once(char::is_whitespace)?;
    (out.status.success() && !stat.starts_with('Z')).then(|| start.trim().to_string())
}

/// When this process started ([`started`]). Asked once: every write of
/// `dev.json` has it.
pub(crate) fn own_start() -> Option<String> {
    static STARTED: OnceLock<String> = OnceLock::new();
    if let Some(s) = STARTED.get() {
        return Some(s.clone());
    }
    let s = started(u64::from(std::process::id()))?;
    Some(STARTED.get_or_init(|| s).clone())
}

/// Whether `pid` is still the process that started at `when` (from
/// `dev.json`); never when either is unknown.
pub(crate) fn is_process(pid: Option<u64>, when: &Value) -> bool {
    match (pid, when.as_str()) {
        (Some(pid), Some(when)) => {
            pid != u64::from(std::process::id()) && start_as(pid, when).as_deref() == Some(when)
        }
        _ => false,
    }
}

/// [`started`], written the way `when` is: on macOS a giong before 1.6.39
/// wrote what `ps` says, and may be the one that runs.
fn start_as(pid: u64, when: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    if !when.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return ps_start(pid);
    }
    let _ = when;
    started(pid)
}

/// Whether `pid` is the giong dev that `dev.json` describes: the start time
/// written with it, and a program of the same name as this one (`dev.json`
/// is in the project folder, which a cloned repository can fill: a pid and a
/// start time alone could aim `giong dev stop` at another program). Never
/// pid 0 or 1.
pub(crate) fn is_runner(pid: Option<u64>, when: &Value) -> bool {
    let own = crate::project::this_giong()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    pid.is_some_and(|p| p > 1)
        && is_process(pid, when)
        && own.is_some()
        && program_name(pid.unwrap_or(0)) == own
}

/// The giong dev that `state`, the `dev.json` of `root`, tells of when it runs
/// as another user, which users who share a project can meet: the system does
/// not say which program that is, so it is none for [`is_runner`], and its
/// files are not those of a runner that was killed.
pub(crate) fn anothers_runner(root: &Path, state: &Value) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let pid = state["pid"].as_u64()?;
        let file = fs::symlink_metadata(state::dir(root).join("dev.json")).ok()?;
        // macOS does not say either when it started.
        let same = cfg!(target_os = "macos") || is_process(Some(pid), &state["pid_started"]);
        let runs = u32::try_from(pid).is_ok_and(crate::unixproc::is_anothers);
        (file.uid() != crate::unixproc::user() && same && runs).then_some(pid)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, state);
        None
    }
}

/// Whether the giong dev that `state`, the `dev.json` of `root`, tells of runs,
/// whoever started it.
pub(crate) fn runs_here(root: &Path, state: &Value) -> bool {
    is_runner(state["pid"].as_u64(), &state["pid_started"])
        || anothers_runner(root, state).is_some()
}

/// Whether `pid` is the service of the runner `runner`: the start time
/// written with it, and that runner as its parent.
pub(crate) fn is_service(pid: Option<u64>, when: &Value, runner: u64) -> bool {
    pid.is_some_and(|p| p > 1) && is_process(pid, when) && parent(pid.unwrap_or(0)) == Some(runner)
}

/// The file name of the program `pid` runs.
pub(crate) fn program_name(pid: u64) -> Option<String> {
    Some(program(pid)?.file_name()?.to_string_lossy().into_owned())
}

/// The program `pid` runs: its path on Linux and macOS, elsewhere perhaps
/// only its name.
fn program(pid: u64) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let exe = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        // A binary rebuilt while it runs.
        let name = exe.file_name()?.to_string_lossy().into_owned();
        Some(exe.with_file_name(name.trim_end_matches(" (deleted)")))
    }
    #[cfg(target_os = "macos")]
    {
        crate::unixproc::program(pid)
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let out = Process::new("ps")
            .args(["-o", "comm=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        Some(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
    }
    #[cfg(not(unix))]
    {
        // The name, which `started` also gives.
        started(pid).map(PathBuf::from)
    }
}

/// The parent of `pid`.
pub(crate) fn parent(pid: u64) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        rest.split_whitespace().nth(1)?.parse().ok()
    }
    #[cfg(target_os = "macos")]
    {
        crate::unixproc::info(pid).map(|p| p.parent)
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let out = Process::new("ps")
            .args(["-o", "ppid=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }
    #[cfg(windows)]
    {
        crate::winproc::parent(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// A service whose runner is gone, as that runner's `dev.json` names it.
#[derive(Debug)]
struct LeftOver {
    pid: u64,
    /// When it started: its pid may be another process's by now.
    when: Value,
    /// Its program, a build of this project, for the same reason.
    exe: PathBuf,
    /// Where its runner served.
    addresses: Vec<SocketAddr>,
}

impl LeftOver {
    /// The services `state` names that still run a program of `target`,
    /// where this project's builds go.
    fn all(state: &Value, target: &Path) -> Vec<LeftOver> {
        let Ok(target) = fs::canonicalize(target) else {
            return Vec::new();
        };
        let addresses: Vec<SocketAddr> = state["addresses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a.as_str()?.parse().ok())
            .collect();
        let one = |pid: &Value, when: &Value, exe: &Value| {
            // The file may be gone; its folder tells whether a link is on the
            // way.
            let exe = Path::new(exe.as_str()?);
            let service = LeftOver {
                pid: pid.as_u64().filter(|p| *p > 1)?,
                when: when.clone(),
                exe: fs::canonicalize(exe.parent()?).ok()?.join(exe.file_name()?),
                addresses: addresses.clone(),
            };
            (service.exe.starts_with(&target) && service.runs()).then_some(service)
        };
        match state["services"].as_array() {
            Some(services) => services
                .iter()
                .filter_map(|s| one(&s["pid"], &s["started"], &s["program"]))
                .collect(),
            // Written by a giong before 1.6.39.
            None => one(
                &state["service_pid"],
                &state["service_started"],
                &state["exe"],
            )
            .into_iter()
            .collect(),
        }
    }

    fn runs(&self) -> bool {
        is_process(Some(self.pid), &self.when)
            && program(self.pid).is_some_and(|p| {
                p == self.exe || (!p.is_absolute() && p.file_name() == self.exe.file_name())
            })
    }

    fn gone_by(&self, until: Instant) -> bool {
        while self.runs() {
            if Instant::now() > until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }
}

/// Waits until `addrs`, where the runner before this one served, can be
/// bound, `limit` at most. A socket outlives its process for a moment when
/// io_uring used it: the kernel ends the ring in the background, up to 15 ms
/// after the process is gone, and the port was refused as in use until then.
/// A port that a process holds is not waited for. Only Linux has io_uring.
pub(crate) fn wait_for_ports(addrs: &[SocketAddr], limit: Duration) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let until = Instant::now() + limit;
    let taken = |a: &SocketAddr| {
        std::net::TcpListener::bind(a).is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
    };
    for addr in addrs {
        while taken(addr) && devctl::listeners(addr.port()).is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Refuses to start when another giong dev serves the project; else the
/// services that one left behind and that still run, and where it served.
fn refuse_if_running(project: &Project) -> Result<(Vec<LeftOver>, Vec<SocketAddr>), Failure> {
    devctl::ask_for_state(&project.root);
    let Some(v) = devctl::read_state(&project.root) else {
        return Ok((Vec::new(), Vec::new()));
    };
    if let Some(pid) = v["pid"].as_u64() {
        let other = anothers_runner(&project.root, &v).is_some();
        if other || is_runner(Some(pid), &v["pid_started"]) {
            let urls: Vec<String> = v["addresses"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str().map(|a| format!("http://{a}")))
                .collect();
            return Err(Failure::new(
                Code::DEV_RUNNING,
                format!(
                    "giong dev already serves this project (pid {pid}{}{})",
                    if other { ", of another user" } else { "" },
                    if urls.is_empty() {
                        String::new()
                    } else {
                        format!(", on {}", urls.join(", "))
                    }
                ),
                "use that one: it rebuilds on every save (giong dev status shows it, giong dev \
                 logs its output); to start over, giong dev stop first",
            ));
        }
    }
    let left_over = LeftOver::all(&v, &project.target_dir);
    let addresses = v["addresses"].as_array().into_iter().flatten();
    let addresses = addresses.filter_map(|a| a.as_str()?.parse().ok()).collect();
    let _ = fs::remove_file(state::dir(&project.root).join("dev.json"));
    Ok((left_over, addresses))
}

/// The package and binary to run, and the package's directory: `--bin`, else
/// the package of the current directory (or the only one with a binary), its
/// `default-run` or its only binary.
pub(crate) fn pick_binary(
    project: &Project,
    bin: Option<&str>,
) -> Result<(String, String, PathBuf), Failure> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| project.root.clone());
    let mut candidates: Vec<(String, String, Option<String>, PathBuf)> = Vec::new();
    for p in project.packages() {
        let name = p["name"].as_str().unwrap_or("").to_string();
        let dir = Path::new(p["manifest_path"].as_str().unwrap_or(""))
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let default_run = p["default_run"].as_str().map(String::from);
        for t in p["targets"].as_array().into_iter().flatten() {
            let is_bin = t["kind"]
                .as_array()
                .is_some_and(|k| k.iter().any(|k| k == "bin"));
            if is_bin {
                candidates.push((
                    name.clone(),
                    t["name"].as_str().unwrap_or("").to_string(),
                    default_run.clone(),
                    dir.clone(),
                ));
            }
        }
    }
    let names = |c: &[&(String, String, Option<String>, PathBuf)]| {
        c.iter()
            .map(|c| c.1.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(bin) = bin {
        return candidates
            .iter()
            .find(|c| c.1 == bin)
            .map(|c| (c.0.clone(), c.1.clone(), c.3.clone()))
            .ok_or_else(|| {
                Failure::new(
                    Code::USAGE,
                    format!("the project has no binary named {bin}"),
                    format!(
                        "its binaries: {}",
                        names(&candidates.iter().collect::<Vec<_>>())
                    ),
                )
            });
    }
    // The package the current directory is in, deepest first.
    let mut here: Vec<&(String, String, Option<String>, PathBuf)> = candidates
        .iter()
        .filter(|c| cwd.starts_with(&c.3))
        .collect();
    if let Some(depth) = here.iter().map(|c| c.3.components().count()).max() {
        here.retain(|c| c.3.components().count() == depth);
    }
    let pool: Vec<&(String, String, Option<String>, PathBuf)> = if here.is_empty() {
        candidates.iter().collect()
    } else {
        here
    };
    let packages: std::collections::BTreeSet<&str> = pool.iter().map(|c| c.0.as_str()).collect();
    if pool.is_empty() {
        return Err(Failure::new(
            Code::USAGE,
            "the project has no binary to run",
            "giong dev runs a service: add src/main.rs, or start one with giong new <name>",
        ));
    }
    if packages.len() == 1 {
        if pool.len() == 1 {
            return Ok((pool[0].0.clone(), pool[0].1.clone(), pool[0].3.clone()));
        }
        if let Some(d) = &pool[0].2 {
            if let Some(c) = pool.iter().find(|c| &c.1 == d) {
                return Ok((c.0.clone(), c.1.clone(), c.3.clone()));
            }
        }
    }
    Err(Failure::new(
        Code::USAGE,
        "the project has several binaries and giong dev runs one",
        format!(
            "name it: giong dev --bin <name> (one of {}), or run giong dev in its package",
            names(&pool)
        ),
    ))
}

/// Where the service listens, and what there is to say about it.
struct Address {
    /// Empty: no `LISTEN` anywhere, the service's own choice.
    listen: Vec<SocketAddr>,
    /// `.env.example` named it, or names one that cannot be used.
    note: Option<String>,
    /// The addresses that other machines could reach
    /// ([`loopback_unless_lan`]).
    network: Vec<Finding>,
}

/// The addresses of the service: `--listen`, else `LISTEN` in the
/// environment, in the `.env` of `settings`, or in their `.env.example`. A
/// project fresh from `giong new` has .env.example and no .env: its LISTEN
/// is the address the service binds by default, and knowing it lets giong
/// dev hand the socket down. Not with `--once`, for a program that may never
/// listen.
fn address(
    flag: Option<&str>,
    lan: bool,
    once: bool,
    settings: &[PathBuf],
) -> Result<Address, Failure> {
    let mut listen = listen_addresses(flag, &dotenv::of_service(settings, ".env"))?;
    let mut note = None;
    if listen.is_empty() && !once {
        match example_listen(&dotenv::of_service(settings, ".env.example")) {
            Ok(addrs) if !addrs.is_empty() => {
                note = Some(format!(
                    "no LISTEN in --listen, the environment or .env: serving on \
                     .env.example's, {}",
                    shown(&addrs)
                ));
                listen = addrs;
            }
            Ok(_) => {}
            Err(f) => note = Some(format!("{} (ignored)", f.what)),
        }
    }
    let (listen, network) = loopback_unless_lan(listen, lan);
    Ok(Address {
        listen,
        note,
        network,
    })
}

/// The addresses a `giong dev --listen <flag>` serves on.
pub(crate) fn listen_by_flag(flag: &str, lan: bool) -> Result<Vec<String>, Failure> {
    let listen = listen_addresses(Some(flag), &[])?;
    Ok(texts(&loopback_unless_lan(listen, lan).0))
}

fn texts(addrs: &[SocketAddr]) -> Vec<String> {
    addrs.iter().map(|a| a.to_string()).collect()
}

fn shown(addrs: &[SocketAddr]) -> String {
    texts(addrs).join(", ")
}

/// `--listen`, else `LISTEN` from the environment, else from `.env`.
fn listen_addresses(
    flag: Option<&str>,
    env_file: &[dotenv::Var],
) -> Result<Vec<SocketAddr>, Failure> {
    let (text, from) = match flag {
        Some(t) => (t.to_string(), "--listen"),
        None => match std::env::var("LISTEN").ok().filter(|v| !v.is_empty()) {
            Some(t) => (t, "LISTEN"),
            None => match env_file.iter().find(|v| v.key == "LISTEN") {
                Some(v) if !v.value.is_empty() => (v.value.clone(), ".env's LISTEN"),
                _ => return Ok(Vec::new()),
            },
        },
    };
    parse_listen(&text, from)
}

/// `LISTEN` from `.env.example`, for when nothing else names the addresses.
fn example_listen(example: &[dotenv::Var]) -> Result<Vec<SocketAddr>, Failure> {
    match example.iter().find(|v| v.key == "LISTEN") {
        Some(v) if !v.value.is_empty() => parse_listen(&v.value, ".env.example's LISTEN"),
        _ => Ok(Vec::new()),
    }
}

/// What to write instead of `text`, which is no address: with the port it
/// names, so that it can be copied.
fn listen_fix(text: &str) -> String {
    let (host, port) = match text.rsplit_once(':') {
        // `::1` is an address without a port.
        Some((host, _)) if host.ends_with(':') => ("", ""),
        Some((host, port)) => (host, port),
        None => ("", text),
    };
    let digits = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    match port.parse::<u16>() {
        Ok(p) if p > 0 => format!(
            "write 127.0.0.1:{p}{}",
            if host.is_empty() {
                ", an address and a port"
            } else {
                " (a name such as localhost can mean 127.0.0.1 or ::1, so giong dev cannot tell \
                 which socket the service binds)"
            }
        ),
        Err(_) if digits => {
            "a port is a number from 1 to 65535: write 127.0.0.1:8080, say".to_string()
        }
        _ => "write the address as numbers, with a port, such as 127.0.0.1:8080".to_string(),
    }
}

/// Comma-separated addresses with a fixed port; `from` names where they
/// came from, for the error.
fn parse_listen(text: &str, from: &str) -> Result<Vec<SocketAddr>, Failure> {
    let mut out = Vec::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let addr: SocketAddr = part.parse().map_err(|_| {
            Failure::new(
                Code::HOST_NAME_BIND,
                format!("{from} is {part:?}, which is not an IP address and port"),
                listen_fix(part),
            )
        })?;
        if addr.port() == 0 {
            return Err(Failure::new(
                Code::USAGE,
                format!("{from} is {part}: port 0 means a new port at each start"),
                "give a fixed port, such as 127.0.0.1:8080",
            ));
        }
        out.push(addr);
    }
    Ok(out)
}

/// 0.0.0.0 and [::] (every network interface) become 127.0.0.1 and ::1 of
/// the same port unless `lan`: a template's LISTEN serves a container in
/// production, while on a laptop it would put the service under
/// development, its giong-mcp and its debug routes on the café's network.
/// Each address that would have been reachable from other machines gives a
/// warning: what giong dev did, or with `lan`, that it is reachable.
fn loopback_unless_lan(listen: Vec<SocketAddr>, lan: bool) -> (Vec<SocketAddr>, Vec<Finding>) {
    let mut findings = Vec::new();
    let listen = listen
        .into_iter()
        .map(|addr| {
            if !addr.ip().is_unspecified() {
                return addr;
            }
            let local = SocketAddr::new(
                match addr {
                    SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                    SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
                },
                addr.port(),
            );
            findings.push(if lan {
                Finding::new(
                    Code::LISTENS_ON_NETWORK,
                    Severity::Warning,
                    format!("the service listens on {addr}: other machines on the network can reach it (--lan)"),
                )
                .detail("its routes, its debug pages and its giong-mcp answer anyone who can reach this machine")
                .fix(format!("drop --lan when you do not need another device: giong dev then serves it on {local}"))
            } else {
                Finding::new(
                    Code::LISTENS_ON_NETWORK,
                    Severity::Warning,
                    format!("LISTEN is {addr}, which other machines could reach: giong dev serves it on {local}"),
                )
                .detail(format!("the service gets LISTEN={local}; 0.0.0.0 and [::] are for a container in production"))
                .fix("pass --lan to keep it reachable from other devices (a phone on the same network), \
                      or set LISTEN to 127.0.0.1:<port> in .env")
            });
            if lan {
                addr
            } else {
                local
            }
        })
        .collect();
    (listen, findings)
}

/// Whether `giong dev` may serve `root` on another port than the one that its
/// files name: they are the same in every worktree of the repository. An
/// address of the environment is meant for this one.
pub(super) fn may_take_another_port(root: &Path) -> bool {
    std::env::var_os("LISTEN").map_or(true, |v| v.is_empty()) && watch::in_linked_worktree(root)
}

/// What `bind` gives for each of `wanted`; when its port is in use, for the
/// first of the `other_ports` after it that is free and that `wanted` does not
/// name too. Fails with the address wanted and why it is not to be had: for
/// one refused for another reason (a port below 1024 without the right to it,
/// an address of another machine) the next port is no answer.
fn on_free_ports<T>(
    wanted: &[SocketAddr],
    other_ports: u16,
    mut bind: impl FnMut(SocketAddr) -> std::io::Result<T>,
) -> Result<Vec<(SocketAddr, T)>, (SocketAddr, std::io::Error)> {
    let mut bound = Vec::new();
    for addr in wanted {
        let why = match bind(*addr) {
            Ok(it) => {
                bound.push((*addr, it));
                continue;
            }
            Err(e) => e,
        };
        let others = match why.kind() {
            std::io::ErrorKind::AddrInUse => other_ports,
            // Windows has no ports that take a right, and says this of one
            // that another program has on every address, or that it keeps.
            std::io::ErrorKind::PermissionDenied if cfg!(windows) => other_ports,
            _ => 0,
        };
        let other = (addr.port()..=addr.port().saturating_add(others))
            .map(|port| {
                let mut other = *addr;
                other.set_port(port);
                other
            })
            .filter(|other| !wanted.contains(other))
            .find_map(|other| Some((other, bind(other).ok()?)));
        bound.push(other.ok_or((*addr, why))?);
    }
    Ok(bound)
}

/// Why `addr` could not be bound, and what to do about it.
#[cfg(unix)]
fn cannot_bind(addr: SocketAddr, e: &std::io::Error) -> Failure {
    Failure::new(
        Code::PORT_IN_USE,
        format!("{addr} cannot be bound: {e}"),
        match e.kind() {
            std::io::ErrorKind::AddrInUse => {
                devctl::port_owner_fix(addr.port()).unwrap_or_else(|| {
                    "another program listens there (a service started by hand?): stop it, or \
                     set another LISTEN in .env"
                        .to_string()
                })
            }
            std::io::ErrorKind::PermissionDenied => {
                "this user may not listen on that port (those below 1024 are the system's): set \
                 another LISTEN in .env, such as 127.0.0.1:8080"
                    .to_string()
            }
            _ => "check the address: it must be one of this machine's".to_string(),
        },
    )
}

/// The `dev` features to turn on for `package`'s build: `giong/dev` when it
/// depends on giong itself, `giong-web/dev` (recording with `Record`) when
/// it depends on giong-web, each by its own name or a rename. A package
/// that reaches giong only through giong-web gets giong's from it
/// (giong-web's `dev` turns on giong's).
fn dev_features(metadata: &Value, package: &str) -> Vec<(&'static str, String)> {
    let Some(p) = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["name"] == package)
    else {
        return Vec::new();
    };
    let deps = p["dependencies"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    ["giong", "giong-web"]
        .into_iter()
        .filter_map(|crate_name| {
            deps.iter()
                .find(|d| d["name"] == crate_name && d["kind"].is_null())
                .map(|d| {
                    let name = d["rename"].as_str().unwrap_or(crate_name);
                    (crate_name, format!("{name}/dev"))
                })
        })
        .collect()
}

/// When a program without an address, spawned at `spawned`, counts as
/// started, as seen at `now`: [`ALIVE_AFTER_MAIN`] after the first `sign`
/// that its own code runs, and never before that long after the spawn;
/// without a sign by `wait` after the spawn, at once (alive counts). `None`
/// while it is still waited for.
fn counts_from(spawned: Instant, now: Instant, sign: bool, wait: Duration) -> Option<Instant> {
    if sign {
        Some((spawned + ALIVE_AFTER_MAIN).max(now + ALIVE_AFTER_MAIN))
    } else if now >= spawned + wait {
        Some((spawned + ALIVE_AFTER_MAIN).max(now))
    } else {
        None
    }
}

/// Whether the project's `crate_name` has the `dev` feature: 1.5 and newer,
/// or from a path (a checkout of the repository). No lock file yet: assume
/// a current one.
fn has_dev_feature(project: &Project, crate_name: &str) -> bool {
    let Ok(lock) = fs::read_to_string(project.root.join("Cargo.lock")) else {
        return true;
    };
    lock_version(&lock, crate_name).map_or(true, |(v, from_path)| {
        from_path || v >= crate::host::Version(1, 5, 0)
    })
}

/// Whether the project's giong takes sockets from giong dev (1.5 and newer,
/// or a giong from a path, such as a checkout of the repository).
#[cfg(unix)]
fn giong_takes_sockets(project: &Project) -> bool {
    let Ok(lock) = fs::read_to_string(project.root.join("Cargo.lock")) else {
        // No lock file yet: the build will make one, with a current giong
        // when a package depends on a giong crate.
        return project.packages().any(|p| {
            p["dependencies"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d["name"].as_str())
                .any(|n| n == "giong" || n.starts_with("giong-"))
        });
    };
    // Without giong in the lock file, nothing in the service takes them: a
    // socket of giong dev's would only hold the port it binds.
    lock_giong_version(&lock)
        .is_some_and(|(v, from_path)| from_path || v >= crate::host::Version(1, 5, 0))
}

/// giong's version in a Cargo.lock, and whether it comes from a path (no
/// `source`).
#[cfg_attr(not(unix), allow(dead_code))] // the shared-socket path is Unix only
fn lock_giong_version(lock: &str) -> Option<(crate::host::Version, bool)> {
    lock_version(lock, "giong")
}

/// A crate's version in a Cargo.lock, and whether it comes from a path.
fn lock_version(lock: &str, crate_name: &str) -> Option<(crate::host::Version, bool)> {
    for block in lock.split("[[package]]") {
        let mut name = None;
        let mut version = None;
        let mut source = false;
        for line in block.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("name = ") {
                name = Some(v.trim_matches('"'));
            } else if let Some(v) = line.strip_prefix("version = ") {
                version = crate::host::parse_version(v.trim_matches('"'));
            } else if line.starts_with("source = ") {
                source = true;
            }
        }
        if name == Some(crate_name) {
            return version.map(|v| (v, !source));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Version;

    /// Why a service ended is in the last lines it wrote, and a busy disk may
    /// take its time for the log (#1289).
    #[test]
    fn the_last_lines_are_waited_for_while_they_are_written() {
        let copies = |slow: Duration| {
            let (all, read) = std::sync::mpsc::channel();
            let reader = Reader::of(&b"first\nlast\n"[..], move |lines| {
                for line in lines.lines() {
                    std::thread::sleep(slow);
                    all.send(line.unwrap()).unwrap();
                }
            });
            (reader, read)
        };
        let (quick, _read) = copies(Duration::ZERO);
        let (slow, read) = copies(HELD_OPEN + HELD_OPEN / 2);
        read_to_the_end(&[quick, slow]);
        assert_eq!(read.try_iter().collect::<Vec<_>>(), ["first", "last"]);
    }

    /// A program that the service started may have its output open.
    #[test]
    fn an_output_that_is_held_open_is_not_waited_for() {
        struct Open(std::sync::mpsc::Receiver<u8>);
        impl Read for Open {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                Ok(self.0.recv().map_or(0, |byte| {
                    buf[0] = byte;
                    1
                }))
            }
        }
        let (holds, open) = std::sync::mpsc::channel();
        let (all, read) = std::sync::mpsc::channel();
        let reader = Reader::of(Open(open), move |lines| {
            lines.lines().for_each(|l| drop(all.send(l.unwrap())));
        });
        b"said\n".iter().for_each(|b| holds.send(*b).unwrap());
        let start = Instant::now();
        read_to_the_end(&[reader]);
        assert!(start.elapsed() < LAST_LINES);
        assert_eq!(read.try_iter().collect::<Vec<_>>(), ["said"]);
    }

    #[test]
    fn what_a_build_older_than_the_files_says_is_not_told() {
        let failed = |code| Err(Failure::new(code, "it failed", "mend it"));
        for code in [Code::CARGO_FAILED, Code::NOT_A_PROJECT, Code::BUILD_SANDBOX] {
            assert!(of_older_files(failed(code)).unwrap().given_up, "{code:?}");
        }
        let refused = of_older_files(failed(Code::BUILD_REFUSED)).unwrap_err();
        assert_eq!(refused.code, Code::BUILD_REFUSED);
        let mut built = build::Outcome::default();
        built.ok = true;
        assert!(of_older_files(Ok(built)).unwrap().given_up);
        let mut refused = build::Outcome::default();
        refused.alarms = vec![Finding::new(Code::BUILD_REFUSED, Severity::Error, "no")];
        assert!(!of_older_files(Ok(refused)).unwrap().given_up);
    }

    /// The project's line may come and go while giong dev runs; it is said
    /// when it does, and not with each save.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_builds_follow_the_projects_line_of_the_sandbox() {
        if !crate::cmd::test::cargo_here() || std::env::var_os("GIONG_BUILD_SANDBOX").is_some() {
            return;
        }
        let above = format!("giong-dev-test-{}-line", std::process::id());
        let above = std::env::temp_dir().join(above);
        let dir = above.join("in");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        let put = |more: &str| {
            let package = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
            fs::write(dir.join("Cargo.toml"), format!("{package}{more}")).unwrap();
        };
        let args = |line: &str| {
            let argv: Vec<String> = line.split(' ').map(String::from).collect();
            crate::args::parse(&argv, COMMAND.flags, COMMAND.max_words).unwrap()
        };
        const ON: &str = "[package.metadata.giong]\nbuild-sandbox = true\n";
        put("");
        let project = Project::at(&dir).unwrap();
        let mut s = Sandbox::of(&args("dev"), &project).unwrap();
        let look_again = |s: &mut Sandbox| {
            let asked = s.asks_again(&project);
            s.decide(&project, asked.map(|from| (from, Project::at(&dir))))
        };
        let mut save = |more: &str| {
            put(more);
            look_again(&mut s).map(|()| s.news().1).map_err(|f| f.code)
        };
        assert_eq!(save(""), Ok("building"));
        assert_eq!(save(ON), Ok("building in the sandbox"));
        assert_eq!(save(ON), Ok("building"));
        let wrong = "[package.metadata.giong]\nbuild-sandbox = 1\n";
        assert_eq!(save(wrong), Err(Code::BUILD_SANDBOX));
        assert_eq!(save(wrong), Err(Code::BUILD_SANDBOX));
        // Nothing builds from this, and cargo says why.
        assert_eq!(save("[\n"), Err(Code::CARGO_FAILED));
        assert_eq!(save(""), Ok("building without the sandbox"));
        assert_eq!(save(""), Ok("building"));
        // cargo's root becomes another file, whose line then counts.
        let workspace = |on: &str| {
            let line = format!("[workspace.metadata.giong]\nbuild-sandbox = {on}\n");
            let text = format!("[workspace]\nmembers = [\"in\"]\n{line}");
            fs::write(above.join("Cargo.toml"), text).unwrap();
        };
        workspace("true");
        assert_eq!(save(""), Ok("building in the sandbox"));
        workspace("false");
        assert_eq!(save(""), Ok("building without the sandbox"));
        fs::remove_file(above.join("Cargo.toml")).unwrap();
        assert_eq!(save(""), Ok("building"));
        // Left to the build, unless somebody was about to say something.
        assert_eq!(save("[\n"), Ok("building"));
        assert_eq!(save("[\nbuild-sandbox = t"), Err(Code::CARGO_FAILED));
        assert_eq!(save(""), Ok("building"));

        // Saved after giong read the project, and before it looked at the
        // files for the first time.
        put(ON);
        let mut late = Sandbox::of(&args("dev"), &project).unwrap();
        look_again(&mut late).unwrap();
        assert_eq!(late.news().1, "building in the sandbox");
        put("");

        // The builds of --warm are not in it.
        let mut warm = Sandbox::of(&args("dev --warm"), &project).unwrap();
        put(ON);
        let f = look_again(&mut warm).unwrap_err();
        assert!(
            f.fix.starts_with("leave out --warm, or build "),
            "{}",
            f.fix
        );
        // Nor is the next one, for which no Cargo.toml changed.
        assert!(warm.asks_again(&project).is_none());
        assert_eq!(look_again(&mut warm).unwrap_err().code, f.code);
        let now = Project::at(&dir).unwrap();
        assert!(Sandbox::of(&args("dev --warm"), &now).is_err());
        assert!(Sandbox::of(&args("dev --warm --once"), &now).is_ok());
        assert!(Sandbox::of(&args("dev --warm --no-sandbox"), &now).is_ok());
        let _ = fs::remove_dir_all(&above);
    }

    #[test]
    fn a_program_without_an_address_counts_from_when_its_code_runs() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let wait = ms(2000);
        // Its first line came 290 ms after the spawn (macOS checked the new
        // program first): 300 ms more.
        assert_eq!(
            counts_from(t0, t0 + ms(290), true, wait),
            Some(t0 + ms(590))
        );
        // A sign right away: never before 300 ms after the spawn.
        assert_eq!(counts_from(t0, t0 + ms(10), true, wait), Some(t0 + ms(310)));
        // No sign yet: waited for, until `wait`; then alive counts.
        assert_eq!(counts_from(t0, t0 + ms(500), false, wait), None);
        assert_eq!(
            counts_from(t0, t0 + ms(2000), false, wait),
            Some(t0 + ms(2000))
        );
        // Where nothing holds a new program back, a program that says
        // nothing counts 300 ms after its spawn, as before.
        let wait = ALIVE_AFTER_MAIN;
        assert_eq!(counts_from(t0, t0 + ms(100), false, wait), None);
        assert_eq!(
            counts_from(t0, t0 + ms(300), false, wait),
            Some(t0 + ms(300))
        );
        assert_eq!(
            counts_from(t0, t0 + ms(320), false, wait),
            Some(t0 + ms(320))
        );
        if cfg!(target_os = "macos") {
            assert_eq!(MAIN_WAIT, Duration::from_secs(2));
        } else {
            assert_eq!(MAIN_WAIT, ALIVE_AFTER_MAIN);
        }
    }

    /// A start that was given up has ended. Its pid was kept for the signal that
    /// ends giong dev, and another program may have it by then.
    #[cfg(unix)]
    #[test]
    fn a_start_that_was_given_up_gets_no_signal_later() {
        let child = Process::new("sleep").arg("600").spawn().unwrap();
        let mut service = Service {
            pid: child.id(),
            child,
            mcp: PathBuf::new(),
            tail: Arc::default(),
            readers: Vec::new(),
            ready: None,
            binds: 0,
            stopped_accepting: false,
            started: None,
            main_panicked: Arc::default(),
            spoke: Arc::default(),
            program: PathBuf::new(),
            fingerprint: None,
        };
        let told = || crate::unixproc::told_with_us(Role::Starting as usize);
        ends_with_us(Role::Starting, Some(service.pid));
        assert_eq!(told(), service.pid as i32);
        end_start(&mut service);
        assert_eq!(told(), 0);
    }

    #[test]
    fn a_build_without_a_ready_signal_is_probed_on_loopback() {
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(probe_address(at("0.0.0.0:8080")), at("127.0.0.1:8080"));
        assert_eq!(probe_address(at("[::]:8080")), at("[::1]:8080"));
        assert_eq!(probe_address(at("127.0.0.2:8080")), at("127.0.0.2:8080"));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bound = listener.local_addr().unwrap();
        assert!(accepts(&[at("127.0.0.1:0"), bound]));
        // Port 0 can never be connected to: nothing accepts there.
        assert!(!accepts(&[at("127.0.0.1:0")]));
        assert!(!accepts(&[]));
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_without_room_in_the_project_moves_to_a_private_folder() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("giong-dev-sock-{}", std::process::id()));
        let short = base.join(".giong");
        fs::create_dir_all(&short).unwrap();
        assert_eq!(mcp_socket(&short, 1).parent(), Some(short.as_path()));
        let long = base.join("a".repeat(120)).join(".giong");
        fs::create_dir_all(&long).unwrap();
        let moved = mcp_socket(&long, 2);
        assert_eq!(moved, short_socket_dir().join("mcp-2.sock"));
        assert!(moved.as_os_str().len() <= MAX_SOCKET_PATH);
        let mode = fs::metadata(short_socket_dir())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        // Asked again (the next start), the folder is accepted as it is.
        assert_eq!(mcp_socket(&long, 3), short_socket_dir().join("mcp-3.sock"));
        // Deleted by `git clean -fdx` while giong dev runs, which does not make
        // it again by itself: a service cannot bind its socket there.
        fs::remove_dir(&short).unwrap();
        assert_eq!(mcp_socket(&short, 4), short_socket_dir().join("mcp-4.sock"));
        let _ = fs::remove_dir(short_socket_dir());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_release_build_turns_on_giongs_dev_feature() {
        let meta = json!({"packages": [
            {"name": "svc", "dependencies": [
                {"name": "serde", "rename": null, "kind": null},
                {"name": "giong", "rename": null, "kind": null},
                {"name": "giong", "rename": null, "kind": "dev"},
            ]},
            {"name": "renamed", "dependencies": [{"name": "giong", "rename": "rt", "kind": null}]},
            {"name": "web-only", "dependencies": [{"name": "giong-web", "rename": null, "kind": null}]},
            {"name": "both", "dependencies": [
                {"name": "giong-web", "rename": "web", "kind": null},
                {"name": "giong", "rename": null, "kind": null},
            ]},
            {"name": "web-dev-only", "dependencies": [{"name": "giong-web", "rename": null, "kind": "dev"}]},
        ]});
        let features = |p: &str| {
            dev_features(&meta, p)
                .into_iter()
                .map(|(c, f)| format!("{c}: {f}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(features("svc"), ["giong: giong/dev"]);
        assert_eq!(features("renamed"), ["giong: rt/dev"]);
        assert_eq!(features("web-only"), ["giong-web: giong-web/dev"]);
        assert_eq!(features("both"), ["giong: giong/dev", "giong-web: web/dev"]);
        assert!(features("web-dev-only").is_empty());
        assert!(dev_features(&meta, "nope").is_empty());
    }

    #[test]
    fn every_interface_becomes_loopback_unless_lan() {
        let addrs: Vec<SocketAddr> = vec![
            "0.0.0.0:8080".parse().unwrap(),
            "[::]:9000".parse().unwrap(),
            "127.0.0.1:7000".parse().unwrap(),
            "192.168.1.5:6000".parse().unwrap(),
        ];
        let (local, findings) = loopback_unless_lan(addrs.clone(), false);
        assert_eq!(
            local,
            [
                "127.0.0.1:8080".parse::<SocketAddr>().unwrap(),
                "[::1]:9000".parse().unwrap(),
                "127.0.0.1:7000".parse().unwrap(),
                "192.168.1.5:6000".parse().unwrap(),
            ]
        );
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().all(|f| f.code == Code::LISTENS_ON_NETWORK
            && f.severity == Severity::Warning
            && f.fix.contains("--lan")));
        let (kept, findings) = loopback_unless_lan(addrs.clone(), true);
        assert_eq!(kept, addrs);
        assert_eq!(findings.len(), 2);
        assert!(findings[0].title.contains("other machines"));
    }

    #[test]
    fn listen_comes_from_the_flag_then_the_environment_then_env_file() {
        let env_file = vec![dotenv::Var {
            key: "LISTEN".into(),
            value: "127.0.0.1:8080".into(),
            line: 1,
        }];
        assert_eq!(
            listen_addresses(Some("127.0.0.1:1, [::1]:2"), &env_file).unwrap(),
            ["127.0.0.1:1".parse().unwrap(), "[::1]:2".parse().unwrap()]
        );
        if std::env::var_os("LISTEN").is_none() {
            assert_eq!(
                listen_addresses(None, &env_file).unwrap(),
                ["127.0.0.1:8080".parse::<SocketAddr>().unwrap()]
            );
            assert!(listen_addresses(None, &[]).unwrap().is_empty());
        }
        let e = listen_addresses(Some("localhost:8080"), &[]).unwrap_err();
        assert_eq!(e.code, Code::HOST_NAME_BIND);
        assert!(listen_addresses(Some("127.0.0.1:0"), &[]).is_err());
    }

    /// A project fresh from `giong new` has `.env.example` and no `.env`:
    /// its LISTEN is used when nothing else names one, and one that cannot
    /// be used there is left aside rather than refusing to run.
    #[test]
    fn listen_falls_back_to_env_example() {
        let var = |value: &str| dotenv::Var {
            key: "LISTEN".into(),
            value: value.into(),
            line: 1,
        };
        assert_eq!(
            example_listen(&[var("127.0.0.1:8080")]).unwrap(),
            ["127.0.0.1:8080".parse::<SocketAddr>().unwrap()]
        );
        assert!(example_listen(&[]).unwrap().is_empty());
        assert!(example_listen(&[var("")]).unwrap().is_empty());
        let e = example_listen(&[var("localhost:8080")]).unwrap_err();
        assert_eq!(e.code, Code::HOST_NAME_BIND);
        assert!(e.what.contains(".env.example"), "{}", e.what);
        assert!(example_listen(&[var("127.0.0.1:0")]).is_err());
    }

    /// The next port is taken only for one that is in use, and never one that
    /// the files name for another address.
    #[test]
    fn a_port_in_use_gives_the_next_free_one() {
        use std::io::ErrorKind::{AddrInUse, PermissionDenied};
        let addrs = |ports: &[u16]| -> Vec<SocketAddr> {
            let at = |port| SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), port);
            ports.iter().map(|port| at(*port)).collect()
        };
        let ports = |wanted: &[u16], others: u16, used: &[u16]| {
            let bind = |a: SocketAddr| match a.port() {
                ..=1023 => Err(PermissionDenied.into()),
                port if used.contains(&port) => Err(AddrInUse.into()),
                port => Ok(port),
            };
            on_free_ports(&addrs(wanted), others, bind)
                .map(|bound| {
                    assert!(bound.iter().all(|(a, port)| a.port() == *port));
                    bound.into_iter().map(|(_, port)| port).collect::<Vec<_>>()
                })
                .map_err(|(a, e)| (a.port(), e.kind()))
        };
        assert_eq!(ports(&[8080], 50, &[]), Ok(vec![8080]));
        assert_eq!(ports(&[8080], 50, &[8080, 8081]), Ok(vec![8082]));
        assert_eq!(ports(&[8080, 8081], 50, &[8080]), Ok(vec![8082, 8081]));
        // Not a worktree, or none free: the error is about the port wanted.
        assert_eq!(ports(&[8080], 0, &[8080]), Err((8080, AddrInUse)));
        assert_eq!(ports(&[8080], 1, &[8080, 8081]), Err((8080, AddrInUse)));
        assert_eq!(ports(&[65535], 50, &[65535]), Err((65535, AddrInUse)));
        // Refused for want of a right, though 1024 is free. Windows asks for
        // none: the port is another's.
        let denied = if cfg!(windows) {
            Ok(vec![1024])
        } else {
            Err((1000, PermissionDenied))
        };
        assert_eq!(ports(&[1000], 50, &[]), denied);
    }

    /// A service on loopback has the port for one that wants every address,
    /// and the other way round: a bind alone does not tell on every system.
    #[test]
    fn a_look_at_a_port_finds_who_answers_on_loopback() {
        for (has, wants) in [("127.0.0.1", "0.0.0.0"), ("0.0.0.0", "127.0.0.1")] {
            let held = std::net::TcpListener::bind((has, 0)).unwrap();
            let port = held.local_addr().unwrap().port();
            let look = || look_at(SocketAddr::new(wants.parse().unwrap(), port));
            assert_eq!(
                look().unwrap_err().kind(),
                std::io::ErrorKind::AddrInUse,
                "{has}"
            );
        }
    }

    /// Several that look for a port at once hold what they found.
    #[cfg(unix)]
    #[test]
    fn a_port_found_free_is_held() {
        // One with a thousand after it.
        let first = std::iter::repeat_with(|| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .find(|l| l.local_addr().unwrap().port() < 60_000)
            .unwrap();
        let wanted = [first.local_addr().unwrap()];
        let bind = || on_free_ports(&wanted, 1000, crate::devsock::listen_on).unwrap();
        let found: Vec<_> = std::thread::scope(|s| {
            let all: Vec<_> = (0..8).map(|_| s.spawn(bind)).collect();
            all.into_iter().flat_map(|t| t.join().unwrap()).collect()
        });
        let mut ports: Vec<u16> = found.iter().map(|(a, _)| a.port()).collect();
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports.len(), 8, "{found:?}");
        assert!(!ports.contains(&wanted[0].port()));
        for (addr, _) in &found {
            assert!(accepts(&[*addr]), "{addr} is not the socket's");
        }
    }

    /// In a workspace the member's `.env` wins over the root's, and any
    /// `.env` over every `.env.example`. `--listen` wins over all: a change to
    /// a file then moves nothing.
    #[test]
    fn a_members_address_wins_and_listen_wins_over_every_file() {
        if std::env::var_os("LISTEN").is_some() {
            return;
        }
        let root = std::env::temp_dir().join(format!("giong-dev-address-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let member = root.join("crates/api");
        fs::create_dir_all(&member).unwrap();
        let settings = dotenv::folders(&root, &member);
        let set = |file: &Path, listen: &str| {
            fs::write(file, format!("LISTEN={listen}\n")).unwrap();
        };
        let at = |flag: Option<&str>, lan: bool, once: bool| {
            let a = address(flag, lan, once, &settings).unwrap();
            (shown(&a.listen), a.note.is_some(), a.network.len())
        };
        let is = |listen: &str, note: bool| (listen.to_string(), note, 0);
        assert_eq!(at(None, false, false), is("", false));
        set(&root.join(".env.example"), "127.0.0.1:1");
        assert_eq!(at(None, false, false), is("127.0.0.1:1", true));
        assert_eq!(at(None, false, true), is("", false), "--once");
        set(&member.join(".env.example"), "127.0.0.1:2");
        assert_eq!(at(None, false, false), is("127.0.0.1:2", true));
        set(&root.join(".env"), "127.0.0.1:3");
        assert_eq!(at(None, false, false), is("127.0.0.1:3", false));
        set(&member.join(".env"), "0.0.0.0:4");
        assert_eq!(at(None, false, false).0, "127.0.0.1:4");
        assert_eq!(at(None, true, false).0, "0.0.0.0:4", "--lan");
        let flag = Some("127.0.0.1:5");
        assert_eq!(at(flag, false, false), is("127.0.0.1:5", false));
        set(&member.join(".env"), "nowhere");
        assert!(address(None, false, false, &settings).is_err());
        assert_eq!(at(flag, false, false), is("127.0.0.1:5", false));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_copies_of_the_same_binary_are_removed() {
        assert!(is_copy_of("app", "app-1234-1.exe"));
        assert!(is_copy_of("app", "app-1234-27.exe"));
        assert!(!is_copy_of("app", "app-worker-1234-1.exe"));
        assert!(!is_copy_of("app", "app-1234.exe"));
        assert!(!is_copy_of("app", "app-1234-1-2.exe"));
        assert!(!is_copy_of("app", "app-12a4-1.exe"));
        assert!(!is_copy_of("app", "app.exe"));
        assert!(is_copy_of("app-worker", "app-worker-9-3.exe"));
        assert!(is_copy_of("app", "app-1234-1"));
        assert!(!is_copy_of("app", "app-worker-1234-1"));
        assert!(!is_copy_of("app", "app-1234"));
    }

    #[test]
    fn a_copy_to_run_has_the_symbols_the_program_names() {
        let root = std::env::temp_dir().join(format!("giong-dev-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        // The linker names them after the crate, which has no hyphens.
        let (exe, symbols) = (root.join("my-app.exe"), root.join("my_app.pdb"));
        fs::write(&exe, "program").unwrap();
        fs::write(&symbols, "symbols").unwrap();
        let copy = copy_to_run(&exe, "7-1").unwrap();
        let dir = root.join("giong-dev").join("my-app-7-1");
        assert_eq!(copy, dir.join("my-app.exe"));
        assert_eq!(fs::read(&copy).unwrap(), b"program");
        assert_eq!(fs::read(dir.join("my_app.pdb")).unwrap(), b"symbols");
        assert!(is_copy_of("my-app", "my-app-7-1"));

        // A build without them starts all the same.
        fs::remove_file(&symbols).unwrap();
        let bare = copy_to_run(&exe, "7-2").unwrap();
        let names = |dir: &Path| fs::read_dir(dir).unwrap().count();
        assert_eq!(names(bare.parent().unwrap()), 1);

        // Both go with all they hold, and so does what an older giong left.
        let old = root.join("giong-dev").join("my-app-6-1.exe");
        fs::write(&old, "program").unwrap();
        for copy in [&dir, bare.parent().unwrap(), &old] {
            remove_copy(copy, &exe);
            assert!(!copy.exists(), "{}", copy.display());
        }
        assert!(copy_to_run(&root.join("none.exe"), "7-3").is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fingerprint_tells_a_binary_written_again_from_a_changed_one() {
        let dir = std::env::temp_dir().join(format!("giong-dev-fp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Past one read of the buffer, and not a whole number of words.
        let bytes: Vec<u8> = (0..(1 << 20) + 13).map(|i| (i * 7 % 251) as u8).collect();
        let (one, two) = (dir.join("one"), dir.join("two"));
        fs::write(&one, &bytes).unwrap();
        fs::write(&two, &bytes).unwrap();
        let fp = fingerprint(&one).unwrap();
        assert_eq!(fp.len, bytes.len() as u64);
        let same = |path: &Path| fp.is_of(&mut File::open(path).unwrap());
        assert!(same(&two));
        for at in [0, 9, PART, 1 << 20, bytes.len() - 1] {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            fs::write(&two, &changed).unwrap();
            assert!(!same(&two), "byte {at}");
        }
        // Two words swapped, and one byte more.
        let mut swapped = bytes.clone();
        swapped.swap(0, 8);
        swapped.swap(1, 9);
        fs::write(&two, &swapped).unwrap();
        assert!(!same(&two));
        let mut longer = bytes.clone();
        longer.push(0);
        fs::write(&two, &longer).unwrap();
        assert!(!same(&two));
        fs::write(&two, &bytes[..bytes.len() - 1]).unwrap();
        assert!(!same(&two));
        // A whole number of parts, and the same with more after it.
        fs::write(&two, &bytes[..2 * PART]).unwrap();
        let whole = fingerprint(&two).unwrap();
        assert!(whole.is_of(&mut &bytes[..2 * PART]));
        assert!(!whole.is_of(&mut &bytes[..2 * PART + 1]));
        assert!(!whole.is_of(&mut &bytes[..PART]));
        assert_eq!(fingerprint(&dir.join("missing")), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Every save waits for this before the new build starts.
    #[test]
    fn a_changed_binary_is_told_by_its_first_part_that_differs() {
        struct Counted<'a>(&'a [u8], usize);
        impl Read for Counted<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.read(buf)?;
                self.1 += n;
                Ok(n)
            }
        }
        let bytes = vec![7u8; 10 * PART + 5];
        let path = std::env::temp_dir().join(format!("giong-dev-part-{}", std::process::id()));
        fs::write(&path, &bytes).unwrap();
        let serving = fingerprint(&path).unwrap();
        fs::remove_file(&path).unwrap();
        // The linker's ID of the program, near the start of the file.
        let mut changed = bytes.clone();
        changed[700] ^= 1;
        let mut file = Counted(&changed, 0);
        assert!(!serving.is_of(&mut file));
        assert_eq!(file.1, PART, "of {} bytes", bytes.len());
        let mut file = Counted(&bytes, 0);
        assert!(serving.is_of(&mut file));
        assert_eq!(file.1, bytes.len());
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(String::from).collect()
    }

    #[test]
    fn a_panic_gives_its_message_and_place() {
        let root = Path::new("/home/k/api");
        let new = lines(
            "listening\n\
             thread 'giong-worker-0' panicked at src/main.rs:78:38:\n\
             bind LISTEN: Os { code: 98, kind: AddrInUse, message: \"Address already in use\" }\n\
             note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\
             thread 'giong-worker-1' panicked at src/main.rs:78:38:\n\
             bind LISTEN: second",
        );
        assert_eq!(
            panic_of(&new, root),
            Some(Panic {
                message: "bind LISTEN: Os { code: 98, kind: AddrInUse, message: \"Address already in use\" }"
                    .into(),
                file: "src/main.rs".into(),
                line: 78,
                column: 38,
            })
        );
        let old = lines("thread 'main' panicked at 'boom, really', /home/k/api/src/lib.rs:3:5");
        assert_eq!(
            panic_of(&old, root),
            Some(Panic {
                message: "boom, really".into(),
                file: "src/lib.rs".into(),
                line: 3,
                column: 5,
            })
        );
        let dep =
            lines("thread 'main' panicked at /home/k/.cargo/registry/src/x/lib.rs:9:1:\noops");
        assert_eq!(
            panic_of(&dep, root).map(|p| p.file),
            Some("/home/k/.cargo/registry/src/x/lib.rs".into())
        );
        assert_eq!(panic_of(&lines("Error: no database"), root), None);
        assert_eq!(
            panic_of(&lines("a log line says panicked at noon"), root),
            None
        );
    }

    /// A service that serves catches the panics of its handlers: one of them
    /// is not why it stopped later.
    #[test]
    fn the_panic_that_ended_a_service_is_told_from_one_it_caught() {
        let all = lines(
            "thread 'giong-1' (4) panicked at src/users.rs:9:1:\nno user 7\n\n\
             thread 'giong-0' (3) panicked at src/main.rs:27:5:\nno disk\n\
             thread 'main' (2) panicked at src/main.rs:30:7:\n\
             called `Result::unwrap()` on an `Err` value: Any { .. }\nbye",
        );
        let message = |starting, by_panic| {
            panic_message(ending_panic(&all, starting, by_panic)).map(|(m, _)| m)
        };
        // The last one, but not the one that only passes it on.
        assert_eq!(message(false, true).as_deref(), Some("no disk"));
        // Killed, or `main` returned an error: no panic ended it.
        assert_eq!(message(false, false), None);
        // At start-up the first is the cause, whatever came of it.
        assert_eq!(message(true, true).as_deref(), Some("no user 7"));
        // Unless the service went on after it and ended for another reason.
        assert_eq!(message(true, false), None);
        // That a panic cannot unwind here is not what went wrong.
        let nested = lines(
            "thread 'main' (2) panicked at src/main.rs:6:39:\nno disk\n\
             thread 'main' (2) panicked at library/core/src/panicking.rs:225:5:\n\
             panic in a function that cannot unwind\n\
             thread caused non-unwinding panic. aborting.",
        );
        let (m, _) = panic_message(ending_panic(&nested, false, true)).expect("a panic");
        assert_eq!(m, "no disk");
        // Only one that passes it on: better than none.
        let passed_on = &all[5..];
        let (m, place) = panic_message(ending_panic(passed_on, false, true)).expect("a panic");
        assert!(m.ends_with("Any { .. }"), "{m}");
        assert_eq!(place, "src/main.rs:30:7");
        assert!(ending_panic(&lines("bye"), false, true).is_empty());
    }

    /// A service that caught a panic and was then aborted by something else
    /// did not end on that panic.
    #[cfg(unix)]
    #[test]
    fn an_abort_is_a_panics_only_when_one_did_it() {
        use std::os::unix::process::ExitStatusExt;
        let caught = "thread '<unnamed>' (4) panicked at src/main.rs:4:35:\ncaught one\n";
        let by_panic = |raw: i32, rest: &str, always: bool| {
            let all = lines(&format!("{caught}{rest}"));
            ended_by_panic(ExitStatus::from_raw(raw), &all, || always)
        };
        let (abort, code) = (libc::SIGABRT, |c: i32| c << 8);
        assert!(by_panic(code(101), "", false));
        assert!(!by_panic(code(1), "", true));
        assert!(!by_panic(libc::SIGKILL, "", true));
        for other in [
            "thread 'main' (2) has overflowed its stack\nfatal runtime error: stack overflow, aborting",
            "memory allocation of 9223372036854775807 bytes failed",
            "",
        ] {
            assert!(!by_panic(abort, other, false), "{other}");
        }
        let nested = "thread 'main' (2) panicked at library/core/src/panicking.rs:233:5:\n\
                      panic in a destructor during cleanup\n\
                      thread caused non-unwinding panic. aborting.";
        assert!(by_panic(abort, nested, false));
        assert!(by_panic(abort, "", true), "panic = \"abort\"");
    }

    #[test]
    fn a_backtrace_keeps_only_the_projects_own_frames() {
        let text = "thread 'main' panicked at src/main.rs:4:5:\n\
                    boom\n\
                    stack backtrace:\n\
                    \x20  0: __rustc::rust_begin_unwind\n\
                    \x20            at /rustc/abc/library/std/src/panicking.rs:676:5\n\
                    \x20  1: core::panicking::panic_fmt\n\
                    \x20            at /rustc/abc/library/core/src/panicking.rs:80:14\n\
                    \x20  2: giong_web::router::dispatch\n\
                    \x20  3: api::main\n\
                    \x20            at ./src/main.rs:4:5\n\
                    \x20  4: api::util::helper\n\
                    \x20            at /home/k/api/src/util.rs:9:1\n\
                    \x20  5: std::rt::lang_start\n\
                    \x20            at /rustc/abc/library/std/src/rt.rs:206:5\n\
                    note: Some details are omitted, run with `RUST_BACKTRACE=full` for a verbose backtrace.\n\
                    after";
        let out = trim_backtraces(&lines(text), Some(Path::new("/home/k/api")));
        assert_eq!(
            out,
            lines(
                "thread 'main' panicked at src/main.rs:4:5:\n\
                 boom\n\
                 stack backtrace (4 frames of the standard library and dependencies left out; .giong/dev.log has them):\n\
                 \x20  3: api::main\n\
                 \x20            at ./src/main.rs:4:5\n\
                 \x20  4: api::util::helper\n\
                 \x20            at /home/k/api/src/util.rs:9:1\n\
                 after"
            )
        );
        // As Windows writes one.
        let windows = "stack backtrace:\n\
                       \x20  0: std::panicking::panic_handler\n\
                       \x20            at /rustc/abc/library\\std\\src\\panicking.rs:676\n\
                       \x20  1: api::main\n\
                       \x20            at .\\src\\main.rs:4\n\
                       \x20  2: tiny::run\n\
                       \x20            at C:\\Users\\k\\.cargo\\registry\\src\\tiny-1.0.0\\src\\lib.rs:9\n\
                       \x20  3: core::ops::function::FnOnce::call_once<void (*)(),tuple$<> >\n\
                       \x20            at /rustc/abc/library\\core\\src\\ops\\function.rs:250";
        assert_eq!(
            trim_backtraces(&lines(windows), None),
            lines(
                "stack backtrace (3 frames of the standard library and dependencies left out; .giong/dev.log has them):\n\
                 \x20  1: api::main\n\
                 \x20            at .\\src\\main.rs:4"
            )
        );
        // Lines that only look like a backtrace's are kept.
        let plain = lines("stack backtrace:\nnot a frame\n12: also kept");
        assert_eq!(trim_backtraces(&plain, None), plain);

        // Requests answered meanwhile: one line after a frame, two after a
        // place, one before the note, and one after it.
        let mut mixed: Vec<String> = lines(text);
        for (at, request) in [(15, "e"), (14, "d"), (10, "c"), (10, "b"), (4, "a")] {
            mixed.insert(at, format!("{{\"path\":\"/{request}\"}}"));
        }
        let mut want = out;
        for (n, request) in ["a", "b", "c", "d", "e"].iter().enumerate() {
            want.insert(7 + n, format!("{{\"path\":\"/{request}\"}}"));
        }
        assert_eq!(
            trim_backtraces(&mixed, Some(Path::new("/home/k/api"))),
            want
        );
    }

    #[test]
    fn the_log_keeps_its_last_part_within_the_cap() {
        let dir = std::env::temp_dir().join(format!("giong-dev-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dev.log");
        let mut log = DevLog::create(&path, 100).unwrap();
        for n in 0..30 {
            log.write_line(format!("line {n:02}\n").as_bytes());
        }
        // 8 bytes a line: a file is at most 100 bytes past one line, the
        // older part in dev.log.1 and nothing older than that.
        let now = fs::read_to_string(&path).unwrap();
        let before = fs::read_to_string(dir.join("dev.log.1")).unwrap();
        assert!(
            now.len() <= 108 && before.len() <= 108,
            "{now:?} {before:?}"
        );
        assert!(now.ends_with("line 29\n"), "{now:?}");
        let both = format!("{before}{now}");
        let numbers: Vec<u32> = both.lines().map(|l| l[5..].parse().unwrap()).collect();
        assert!(numbers.windows(2).all(|w| w[1] == w[0] + 1), "{both}");
        assert!(numbers[0] > 0, "{both}");
        // A new session starts both afresh.
        let mut log = DevLog::create(&path, 100).unwrap();
        log.write_line(b"new\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
        assert!(!dir.join("dev.log.1").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_service_without_its_database_is_told_to_start_it() {
        let log = Path::new(".giong/dev.log");
        let fix = exit_fix(
            "pg1: GIONG-E3002: cannot connect to 127.0.0.1:5432: Connection refused (os error 111)",
            None,
            log,
        );
        assert!(fix.contains("giong db up"), "{fix}");
        let fix = exit_fix(
            "pg1: DATABASE_URL is not set; give postgres://user:password@host/db",
            Some("DATABASE_URL is not set; give postgres://user:password@host/db"),
            log,
        );
        assert!(
            fix.contains("giong db up") && fix.contains("DATABASE_URL"),
            "{fix}"
        );
        let tail = "thread 'main' panicked at src/main.rs:3:5:\nboom";
        let fix = exit_fix(tail, Some("boom"), log);
        assert!(fix.contains("a panic names the file"), "{fix}");
        assert!(!fix.contains("giong db up"), "{fix}");
    }

    #[test]
    fn a_service_without_a_setting_is_told_where_to_set_it() {
        let log = Path::new(".giong/dev.log");
        for (said, name, verb) in [
            ("API_KEY is not set", "API_KEY", "set"),
            ("API_KEY: NotPresent", "API_KEY", "set"),
            ("WORKERS=\"two\" is not a number", "WORKERS", "correct"),
        ] {
            let fix = exit_fix(&format!("shop: {said}"), Some(said), log);
            assert!(fix.starts_with(&format!("{verb} {name} in .env")), "{fix}");
        }
        // Not when only a line before the last one names a variable.
        let fix = exit_fix("RUST_LOG is not set\nshop: no disk", Some("no disk"), log);
        assert!(!fix.contains("RUST_LOG"), "{fix}");
    }

    #[test]
    fn an_address_that_is_none_gets_one_to_copy() {
        for (text, want) in [
            (
                "localhost:3000",
                "write 127.0.0.1:3000 (a name such as localhost",
            ),
            ("3000", "write 127.0.0.1:3000, an address and a port"),
            (":3000", "write 127.0.0.1:3000, an address and a port"),
            ("127.0.0.1:99999", "a port is a number from 1 to 65535"),
            ("127.0.0.1", "write the address as numbers, with a port"),
            ("::1", "write the address as numbers, with a port"),
        ] {
            let failure = parse_listen(text, "LISTEN").unwrap_err();
            assert!(failure.fix.starts_with(want), "{text}: {}", failure.fix);
        }
    }

    #[test]
    fn a_long_first_build_says_that_it_goes_on() {
        let at = |s: u64, told: &mut u32, n: usize| still_building(Duration::from_secs(s), told, n);
        let mut told = 0;
        assert_eq!(at(3, &mut told, 2), None);
        let first = at(4, &mut told, 7).unwrap();
        assert!(first.contains("dependencies are compiled once"), "{first}");
        assert!(first.contains("7 crates compiled so far"), "{first}");
        assert_eq!(at(13, &mut told, 9), None);
        let second = at(14, &mut told, 1).unwrap();
        assert_eq!(
            second,
            "still building after 14 s (1 crate compiled so far)"
        );
        // A machine that slept for a minute says it once, not six times.
        assert!(at(80, &mut told, 0).is_some());
        assert_eq!(at(81, &mut told, 0), None);
    }

    #[test]
    fn a_port_in_use_is_told_on_every_system() {
        for tail in [
            "called `Result::unwrap()` on an `Err` value: Os { code: 98, kind: AddrInUse, message: \"Address already in use\" }",
            "Error: Address already in use (os error 48)",
            "bind: Only one usage of each socket address (protocol/network address/port) is normally permitted. (os error 10048)",
            "An attempt was made to access a socket in a way forbidden by its access permissions. (os error 10013)",
            "called `Result::unwrap()` on an `Err` value: Os { code: 10013, kind: PermissionDenied, message: \"verboten\" }",
        ] {
            assert!(says_port_in_use(tail), "{tail}");
        }
        for tail in [
            "thread 'main' panicked at src/main.rs:3:5:\nboom",
            // A firewall between the service and its database.
            "GIONG-E3002: cannot connect to db.lan:5432: verboten (os error 10013)",
        ] {
            assert!(!says_port_in_use(tail), "{tail}");
        }
    }

    #[test]
    fn the_start_of_this_process_is_what_another_one_reads() {
        assert!(own_start().is_some());
        assert_eq!(own_start(), started(u64::from(std::process::id())));
    }

    #[test]
    fn the_lock_file_says_which_giong() {
        let lock = "version = 4\n\n[[package]]\nname = \"giong\"\nversion = \"1.4.2\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"x\"\nversion = \"0.1.0\"\n";
        assert_eq!(lock_giong_version(lock), Some((Version(1, 4, 2), false)));
        let path = "[[package]]\nname = \"giong\"\nversion = \"1.3.0\"\ndependencies = []\n";
        assert_eq!(lock_giong_version(path), Some((Version(1, 3, 0), true)));
        assert_eq!(lock_giong_version("[[package]]\nname = \"a\"\n"), None);
        let both = "[[package]]\nname = \"giong\"\nversion = \"1.5.0\"\nsource = \"registry+x\"\n\n\
                    [[package]]\nname = \"giong-web\"\nversion = \"1.4.0\"\nsource = \"registry+x\"\n";
        assert_eq!(
            lock_version(both, "giong-web"),
            Some((Version(1, 4, 0), false))
        );
        assert_eq!(lock_version(both, "giong"), Some((Version(1, 5, 0), false)));
    }

    /// A panic in a handler: the hook's lines on stderr (either form of
    /// Rust's), then giong-web's `Logger` line for the `500` on stdout,
    /// which names the request. Bounded, oldest out first.
    #[test]
    fn runtime_panics_are_read_from_the_output_with_their_request() {
        let root = Path::new("/home/me/shop");
        let mut err = PanicScan::default();
        let mut out = PanicScan::default();
        let mut recent = RecentErrors::default();
        let feed = |scan: &mut PanicScan, recent: &mut RecentErrors, line: &str| match scan
            .feed(line, root)
        {
            Some(PanicLine::Panic(message, place)) => recent.panicked(RuntimeError {
                pid: 7,
                message,
                place,
                ..RuntimeError::default()
            }),
            Some(PanicLine::Answered(mut request)) => {
                request.pid = 7;
                recent.answered(request);
            }
            Some(PanicLine::Failed(mut request)) => {
                request.pid = 7;
                recent.push(request);
            }
            None => {}
        };
        feed(&mut out, &mut recent, "listening on 127.0.0.1:8080");
        feed(
            &mut err,
            &mut recent,
            "thread 'giong-worker-0' panicked at /home/me/shop/src/routes.rs:12:5:",
        );
        assert!(recent.errors.is_empty());
        feed(&mut err, &mut recent, "no user 7");
        feed(
            &mut err,
            &mut recent,
            "note: run with `RUST_BACKTRACE=1` ...",
        );
        assert_eq!(recent.errors.len(), 1);
        assert!(recent.changed);
        feed(
            &mut out,
            &mut recent,
            r#"{"ts":"2026-12-10T08:40:01.123456Z","level":"error","event":"request","method":"GET","path":"/users/7","route":"/users/{id}","status":500,"duration_us":153,"bytes":64,"request_id":"5f3a","peer":"127.0.0.1:5","worker":0,"error":{"code":"GIONG-E1210","detail":"internal error","cause":"the handler panicked: no user 7"}}"#,
        );
        assert_eq!(recent.errors.len(), 1);
        let e = &recent.errors[0];
        assert_eq!(e.message, "no user 7");
        assert_eq!(e.place, Some(("src/routes.rs".to_string(), 12, 5)));
        assert_eq!(e.method.as_deref(), Some("GET"));
        assert_eq!(e.path.as_deref(), Some("/users/7"));
        assert_eq!(e.route.as_deref(), Some("/users/{id}"));
        assert_eq!(e.request_id.as_deref(), Some("5f3a"));
        assert_eq!(e.status, Some(500));
        let v = e.to_json();
        assert_eq!(v["kind"], "panic");
        assert_eq!(v["file"], "src/routes.rs");
        assert_eq!(v["line"], 12);

        // Rust before 1.73, and a Logger line whose hook output was not
        // seen: an error of its own, without a place.
        feed(
            &mut err,
            &mut recent,
            "thread 'main' panicked at 'index out of bounds', src/main.rs:3:9",
        );
        assert_eq!(
            recent.errors[1].place,
            Some(("src/main.rs".to_string(), 3, 9))
        );
        assert_eq!(recent.errors[1].message, "index out of bounds");
        feed(
            &mut out,
            &mut recent,
            r#"{"level":"error","method":"POST","path":"/x","route":null,"status":500,"error":{"code":"GIONG-E1210","cause":"a middleware panicked: lost"}}"#,
        );
        assert_eq!(recent.errors.len(), 3);
        assert_eq!(recent.errors[2].message, "lost");
        assert_eq!(recent.errors[2].place, None);
        assert_eq!(recent.errors[2].route, None);
        assert_eq!(recent.errors[2].method.as_deref(), Some("POST"));
        // The two pipes the other way round: the Logger line is read
        // before the hook's lines, and they are still one error. (The
        // request without a place above keeps its own message's panics.)
        feed(
            &mut out,
            &mut recent,
            r#"{"level":"error","method":"GET","path":"/boom","route":"/boom","status":500,"error":{"code":"GIONG-E1210","cause":"the handler panicked: late hook"}}"#,
        );
        assert_eq!(recent.errors.len(), 4);
        assert_eq!(recent.errors[3].place, None);
        feed(
            &mut err,
            &mut recent,
            "thread 'giong-worker-0' panicked at /home/me/shop/src/main.rs:12:62:",
        );
        feed(&mut err, &mut recent, "late hook");
        feed(
            &mut err,
            &mut recent,
            "note: run with `RUST_BACKTRACE=1` ...",
        );
        assert_eq!(recent.errors.len(), 4, "one panic became two errors");
        assert_eq!(
            recent.errors[3].place,
            Some(("src/main.rs".to_string(), 12, 62))
        );
        assert_eq!(recent.errors[3].route.as_deref(), Some("/boom"));
        assert_eq!(recent.errors[2].place, None);
        // `assert_eq!` writes three lines: the hook's message is read to the
        // end of the first, the log line has them all. One error in either
        // order, with the whole message.
        recent.errors.clear();
        let hook = "assertion `left == right` failed: the sum";
        let logged = |path: &str| {
            format!(
                r#"{{"level":"error","event":"request","method":"GET","path":"{path}","route":null,"status":500,"error":{{"code":"GIONG-E1210","cause":"the handler panicked: {hook}\n  left: 1\n right: 2"}}}}"#
            )
        };
        let at = "thread 'giong-worker-0' panicked at src/sum.rs:4:5:";
        feed(&mut err, &mut recent, at);
        feed(&mut err, &mut recent, hook);
        feed(&mut err, &mut recent, "  left: 1");
        feed(&mut err, &mut recent, " right: 2");
        feed(&mut out, &mut recent, &logged("/first"));
        feed(&mut out, &mut recent, &logged("/second"));
        feed(&mut err, &mut recent, at);
        feed(&mut err, &mut recent, hook);
        assert_eq!(recent.errors.len(), 2, "{:?}", recent.errors);
        for (e, path) in recent.errors.iter().zip(["/first", "/second"]) {
            assert_eq!(e.message, format!("{hook}\n  left: 1\n right: 2"));
            assert_eq!(e.path.as_deref(), Some(path));
            assert_eq!(e.place, Some(("src/sum.rs".to_string(), 4, 5)));
        }
        // Other lines are not errors of a request.
        for line in [
            r#"{"level":"info","event":"request","method":"GET","path":"/\"status\":500","status":200}"#,
            r#"{"level":"error","event":"upstream","method":"GET","status":502}"#,
            r#"{"level":"error","status":500,"error":{"code":"GIONG-E1210","cause":"db down"}}"#,
            r#"{"level":"info","event":"request cancelled","method":"GET","status":null}"#,
            "a log line says panicked at noon",
            r#"{not json "status":500"#,
        ] {
            assert_eq!(out.feed(line, root), None, "{line}");
        }
        for i in 0..10 {
            recent.push(RuntimeError {
                message: format!("m{i}"),
                ..RuntimeError::default()
            });
        }
        assert_eq!(recent.errors.len(), RECENT_ERRORS);
        assert_eq!(recent.errors[0].message, "m5");
    }
    /// A handler's error answered with a `5xx`: its cause is in giong-web's
    /// log line and nowhere else, so it is kept with its request.
    #[test]
    fn a_5xx_that_is_no_panic_is_kept_with_its_cause() {
        let root = Path::new("/home/me/shop");
        let mut out = PanicScan::default();
        let mut failed = |line: &str| match out.feed(line, root) {
            Some(PanicLine::Failed(e)) => e,
            other => panic!("{line}: {other:?}"),
        };
        // As the Logger writes it.
        let e = failed(
            r#"{"ts":"2026-12-25T01:43:19.582361Z","level":"error","event":"request","method":"GET","path":"/users/1","route":"/users/{id}","status":500,"duration_us":339,"bytes":192,"request_id":"7cba","peer":"127.0.0.1:34362","worker":1,"error":{"code":"GIONG-E1210","detail":"the server failed to answer this request; the cause is in its log","cause":"no such column: nme"}}"#,
        );
        let v = e.to_json();
        assert_eq!(v["kind"], "error");
        assert_eq!(v["message"], "no such column: nme");
        assert_eq!(v["method"], "GET");
        assert_eq!(v["path"], "/users/1");
        assert_eq!(v["route"], "/users/{id}");
        assert_eq!(v["status"], 500);
        assert_eq!(v["code"], "GIONG-E1210");
        assert_eq!(v["request_id"], "7cba");
        // An app without a Logger, on stderr: no path.
        let e = failed(
            r#"{"ts":"2026-12-25T01:43:19.582361Z","level":"error","event":"error","method":"POST","route":"/orders","status":503,"error":{"code":"GIONG-E1211","detail":"busy","cause":"GIONG-E3002: cannot connect"},"worker":0}"#,
        );
        assert_eq!((e.status, e.path), (Some(503), None));
        assert_eq!(e.message, "GIONG-E3002: cannot connect");
        // Without a cause, what the client was told; without an error (a
        // response the handler made itself), that nothing says why.
        let e = failed(
            r#"{"level":"error","event":"request","method":"GET","path":"/a","route":"/a","status":502,"error":{"code":"upstream_down","detail":"the shop is closed"}}"#,
        );
        assert_eq!(e.message, "the shop is closed");
        let e = failed(
            r#"{"level":"error","event":"request","method":"GET","path":"/b","route":"/b","status":500,"bytes":0}"#,
        );
        assert!(e.message.contains("no cause"), "{}", e.message);
        // Bounded, whatever the statement in a database's error.
        let e = failed(&format!(
            r#"{{"level":"error","event":"request","method":"GET","path":"/{}","route":null,"status":500,"error":{{"code":"GIONG-E1210","cause":"{}"}}}}"#,
            "p".repeat(4000),
            "SELECT ".repeat(1000)
        ));
        assert_eq!(e.message.chars().count(), CAUSE + 3);
        assert!(e.path.is_some_and(|p| p.len() < 320));
    }
}
