//! Runs `cargo build` / `cargo check` / `cargo clippy` with JSON messages and
//! turns the compiler's diagnostics into findings.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use giong_json::Value;

use crate::buildbox::{self, Build, Switch, Unready};
use crate::cmd::test::LEFT_OPEN;
use crate::code::Code;
use crate::leash::{
    kill_family, kill_tree, leashed, leashed_apart, let_go, start, stopped_to_ask, Priority,
};
use crate::project::{cargo, cargo_missing};
use crate::report::{Edit, Failure, Finding, Severity};
use crate::watch;

/// Makes a target directory with what cargo gives one that it makes: a tag,
/// by which programs that back files up go, and giong's store, and on Windows
/// the mark that keeps its files out of the search index. Not on macOS, where
/// cargo tells Time Machine too.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub fn as_cargo_makes(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    #[cfg(windows)]
    crate::winproc::leave_out_of_index(dir);
    std::fs::write(
        dir.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n\
         # This file is a cache directory tag created by giong, in cargo's place.\n\
         # For information about cache directory tags see https://bford.info/cachedir/\n",
    )
}

/// What one cargo run produced.
#[derive(Debug, Default)]
pub struct Outcome {
    pub ok: bool,
    pub findings: Vec<Finding>,
    /// How many of `findings` are errors of the compiler: the first ones. One
    /// mistake in a macro can make 100,000, too many to count for each.
    errors: usize,
    /// Rendered diagnostics, for people, errors first.
    pub rendered: Vec<String>,
    /// Programs that `cargo build` built (path, target name): in the build
    /// sandbox, those that are where cargo puts them.
    pub executables: Vec<(PathBuf, String)>,
    pub took: Duration,
    /// The last lines cargo itself wrote to stderr (dependency resolution,
    /// a manifest error), for when it failed before compiling.
    pub stderr_tail: Vec<String>,
    /// Cargo's own warnings about a manifest (its lints, such as
    /// `cargo::unused_dependencies`), which it writes as text on stderr.
    pub manifest: Vec<Finding>,
    /// The directories of the packages the build read from disk: the
    /// project's own and its path dependencies, a `[patch]` with a path
    /// too. Cargo names every package of the build, also one that was
    /// fresh. After an error, only the packages it came to before.
    pub local: BTreeSet<PathBuf>,
    /// Cargo's last message, `build-finished`: whether the build succeeded.
    /// Everything it builds is written by then, and none of its compilers
    /// runs any more.
    pub finished: Option<bool>,
    /// The wait for cargo to exit, when the outcome was given before that
    /// ([`run_for_service`]). Cargo holds its lock on the build directory for a
    /// part of it.
    pub leaving: Option<std::thread::JoinHandle<()>>,
    /// How many crates were compiled so far, not those that were fresh.
    pub compiled: usize,
    /// When the last build script of a package read from disk had run, by
    /// cargo's messages: such a script may write files of the project. Cargo
    /// names one that did not have to run too, but does so at once. `None`
    /// without any.
    pub scripts_until: Option<SystemTime>,
    /// The packages whose script was compiled, and that did not end yet.
    scripts: BTreeSet<String>,
    /// What the build sandbox refused that no build needs. That is told also
    /// when the files are newer than the build: a script that has been there
    /// may ask for nothing the next time.
    pub alarms: Vec<Finding>,
    /// It was ended before it was done, and this is only the alarms, or what it
    /// came to in its time ([`run_showing`]). Or it is older than a save.
    pub given_up: bool,
    /// It was ended because something in it asks at the terminal, where this
    /// one may not ([`Terminal::Written`]). Also `given_up`.
    pub asks: bool,
}

impl Outcome {
    /// Of a build that was ended before it began.
    pub fn ended() -> Outcome {
        Outcome {
            given_up: true,
            ..Outcome::default()
        }
    }

    /// The build is over: a script that failed, or was ended with it, is not
    /// named again.
    fn over(&mut self) {
        if !self.scripts.is_empty() {
            self.scripts_until = Some(SystemTime::now());
        }
    }
}

/// The variable for cargo's environment that keeps its incremental cache
/// where only `CI` turned it off, for a debug build in `root` with one of
/// `profiles` ([`FOR_DEV`], [`FOR_TESTS`]).
///
/// Cargo 1.99 and later compiles without the cache when the environment has
/// `CI`, whatever the value and whatever `[profile.dev]` says, so that an edit
/// costs a whole compile of its crate. The shell of a coding agent often sets
/// `CI` for its tools to print plainly, and the builds of `giong dev` are the
/// ones it waits for. The tests are built the same way where `giong dev` runs
/// or ran: cargo keeps what it compiled with the cache and without it apart,
/// so neither would find the other's work.
///
/// None when the user chose: `CARGO_INCREMENTAL` or `CARGO_BUILD_INCREMENTAL`
/// is set, or a file or a variable turns it off for one of the profiles, or
/// names a wrapper around rustc. That is most often sccache, which keeps no
/// incremental build and ends with an error when it sees
/// `CARGO_INCREMENTAL=1`: no build would work.
pub fn incremental_in_ci(root: &Path, profiles: &[&str]) -> Option<(&'static str, &'static str)> {
    let env = |key: &str| std::env::var_os(key).map(|v| v.to_string_lossy().into_owned());
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cargo")))
        .or_else(|| Some(PathBuf::from(std::env::var_os("USERPROFILE")?).join(".cargo")));
    let configs = root
        .ancestors()
        .map(|d| d.join(".cargo"))
        .chain(cargo_home)
        .flat_map(|d| [d.join("config.toml"), d.join("config")]);
    let files = std::iter::once(root.join("Cargo.toml")).chain(configs);
    let files = files.filter_map(|f| std::fs::read_to_string(f).ok());
    only_ci_says_so(&env, files, profiles).then_some(("CARGO_INCREMENTAL", "1"))
}

/// The profile of the debug builds of `giong dev`.
pub const FOR_DEV: &[&str] = &["dev"];
/// That of `cargo test`, which has the settings of `dev` it does not change.
pub const FOR_TESTS: &[&str] = &["dev", "test"];

/// The variables that name a wrapper around rustc.
const RUSTC_WRAPPERS: [&str; 4] = [
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
];

fn only_ci_says_so(
    env: &dyn Fn(&str) -> Option<String>,
    mut files: impl Iterator<Item = String>,
    profiles: &[&str],
) -> bool {
    let off_for = |p: &&str| {
        let key = format!("CARGO_PROFILE_{}_INCREMENTAL", p.to_uppercase());
        env(&key).is_some_and(|v| v == "false")
    };
    env("CI").is_some()
        && env("CARGO_INCREMENTAL").is_none()
        && env("CARGO_BUILD_INCREMENTAL").is_none()
        && !profiles.iter().any(off_for)
        && !RUSTC_WRAPPERS
            .iter()
            .any(|key| env(key).is_some_and(|v| !v.is_empty()))
        && !files.any(|text| crate::manifest::turns_incremental_off(&text, profiles))
}

/// How [`run`] asks cargo for its messages. `giong dev --warm` passes the
/// same to the `giong check` it runs ahead.
pub const MESSAGE_FORMAT: &str = "--message-format=json-diagnostic-rendered-ansi";

/// How often [`run_for_service`] asks whether to give the build up.
const ASK_EVERY: Duration = Duration::from_millis(25);

/// Called with what cargo says while it runs: each line of its standard
/// error, and its progress bar each time it is drawn.
pub type Said = Box<dyn FnMut(&str) + Send>;

/// `cargo <subcommand> --message-format=json <args>` in `dir`, in the build
/// sandbox when `switch` is on.
pub fn run(
    dir: &Path,
    subcommand: &str,
    args: &[String],
    switch: &Switch,
) -> Result<Outcome, Failure> {
    let start = Instant::now();
    let sandbox = Build::prepare(dir, subcommand, args, switch);
    let mut out = run_showing(dir, subcommand, args, &[], sandbox, |_| {}, None)?;
    out.took = start.elapsed();
    Ok(out)
}

/// [`run`] of a build that is prepared, with variables added to cargo's
/// environment, and each line that cargo itself writes given to `show` as it
/// comes. It is given up at `until`.
pub fn run_showing(
    dir: &Path,
    subcommand: &str,
    args: &[String],
    env: &[(&str, &str)],
    sandbox: Result<Build, Unready>,
    show: fn(&str),
    until: Option<Instant>,
) -> Result<Outcome, Failure> {
    let start = Instant::now();
    let sandbox = match sandbox {
        Ok(sandbox) => sandbox,
        Err(why) => return no_build(why),
    };
    let mut run = Running::new(dir, subcommand, args, env, sandbox);
    run.to_the_end = true;
    run.until = until;
    run.complete(show, start)
}

/// When a cargo exited, or when nobody waited for it any more.
#[derive(Default)]
struct End(Arc<OnceLock<Instant>>);

impl End {
    fn is_now(&self) {
        self.0.get_or_init(Instant::now);
    }
}

impl Drop for End {
    fn drop(&mut self) {
        self.is_now();
    }
}

/// What a cargo writes to its standard error, up to [`LEFT_OPEN`] after its
/// `end`: what it started and left behind (a helper of git's or of ssh's) may
/// have it open for as long as that runs.
fn up_to_its_end(child: &mut Child, end: &End) -> impl std::io::Read + Send {
    let mut stderr = child.stderr.take().expect("piped");
    let (some, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0; 8 << 10];
        loop {
            match std::io::Read::read(&mut stderr, &mut buf) {
                Ok(0) => return,
                // Also once nobody listens: what runs on may still write.
                Ok(n) => drop(some.send(buf[..n].to_vec())),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
    UpToItsEnd {
        read,
        ended: Arc::clone(&end.0),
        left: std::io::Cursor::default(),
    }
}

/// See [`up_to_its_end`].
struct UpToItsEnd {
    read: Receiver<Vec<u8>>,
    ended: Arc<OnceLock<Instant>>,
    left: std::io::Cursor<Vec<u8>>,
}

impl std::io::Read for UpToItsEnd {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.left.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            let ended = self.ended.get();
            let wait = ended.map_or(LEFT_OPEN, |at| LEFT_OPEN.saturating_sub(at.elapsed()));
            match self.read.recv_timeout(wait.min(ASK_EVERY)) {
                Ok(some) => self.left = std::io::Cursor::new(some),
                Err(RecvTimeoutError::Timeout) if !wait.is_zero() => {}
                Err(_) => return Ok(0),
            }
        }
    }
}

/// The lines cargo writes to stdout, through a channel that ends when they
/// do: whoever reads them can do something else between two.
fn stdout_lines(child: &mut Child) -> Receiver<String> {
    let stdout = child.stdout.take().expect("piped");
    let (lines, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in lossy_lines(stdout) {
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    read
}

/// [`run`] with variables added to cargo's environment, for a build whose
/// binary is started next: the outcome is given as soon as cargo says that
/// the build is done ([`Running::told`]).
///
/// `give_up` is asked before cargo starts, and every [`ASK_EVERY`] until then,
/// with how many crates cargo has compiled: the first build of a project can
/// take minutes, and cargo prints nothing to a pipe. When it says so the build
/// ends, with every process cargo started ([`Outcome::given_up`]). So does one
/// that has to ask a person where it cannot ([`Outcome::asks`]). With `said`,
/// cargo is asked for its progress bar there.
pub fn run_for_service(
    dir: &Path,
    args: &[String],
    env: &[(&str, &str)],
    switch: &Switch,
    said: Option<Said>,
    terminal: Terminal,
    give_up: &mut dyn FnMut(usize) -> bool,
) -> Result<Outcome, Failure> {
    let start = Instant::now();
    let said = said.map(|said| Arc::new(Mutex::new(said)));
    let listener = || {
        let said = Arc::clone(said.as_ref()?);
        let tell = move |text: &str| (said.lock().unwrap_or_else(|e| e.into_inner()))(text);
        Some(Box::new(tell) as Said)
    };
    // What it needs for the sandbox is fetched as in a build: it may be asked
    // for, take minutes, and be ended.
    let mut asked = false;
    let sandbox = Build::prepare_with(dir, "build", args, switch, &mut |cmd| {
        let out = output(cmd, listener(), terminal, &mut || give_up(0))?;
        asked = matches!(out, Err(Over { asks: true }));
        Ok(out.ok())
    });
    let sandbox = match sandbox {
        Ok(sandbox) => sandbox,
        Err(why) => {
            return no_build(why).map(|out| Outcome { asks: asked, ..out });
        }
    };
    let mut run = Running::new(dir, "build", args, env, sandbox);
    run.said = listener();
    let cmd = run.command();
    run.watched(cmd, terminal, start, give_up)
}

/// A cargo that was ended before it was done; `asks` as in
/// [`Outcome::asks`].
struct Over {
    asks: bool,
}

/// How a cargo came to its end ([`attend`]).
enum Ended<T> {
    /// By itself. The thread has read its standard error.
    Exited(ExitStatus, std::thread::JoinHandle<T>),
    /// It goes on, but has said all that was waited for.
    Told(Child),
    Over(Over),
}

/// Runs `cmd`, a cargo in the sandbox if it is `boxed`, whose standard error
/// `errors` reads. `step` gets each line of its standard output, and says
/// whether that was all that is waited for. Before it starts, and every
/// [`ASK_EVERY`], it gets none, and says whether to end it, with every process
/// it started.
fn attend<T>(
    cmd: Command,
    boxed: bool,
    terminal: Terminal,
    errors: impl FnOnce(&mut Child, &End) -> std::thread::JoinHandle<T>,
    step: &mut dyn FnMut(Option<&str>) -> bool,
) -> Result<Ended<T>, Failure> {
    if step(None) {
        return Ok(Ended::Over(Over { asks: false }));
    }
    let Started {
        mut child,
        end,
        mut with_us,
    } = begin(cmd, boxed, terminal).map_err(cargo_missing)?;
    let ended = End::default();
    let err_thread = errors(&mut child, &ended);
    let read = stdout_lines(&mut child);
    let mut heard = false;
    let mut asked = Instant::now();
    let mut exited = None;
    loop {
        let mut all_read = false;
        match read.recv_timeout(ASK_EVERY.saturating_sub(asked.elapsed())) {
            Ok(line) => {
                heard = true;
                if step(Some(&line)) {
                    return Ok(Ended::Told(child));
                }
            }
            Err(RecvTimeoutError::Timeout) => all_read = true,
            // What it says there ends when it does.
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if asked.elapsed() >= ASK_EVERY {
            if exited.is_none() {
                exited = child.try_wait().map_err(cargo_missing)?;
                if exited.is_some() {
                    ended.is_now();
                    // Its number may be another's from now on.
                    with_us = None;
                }
            }
            // Something it left behind has its standard output open. (What it
            // wrote may take longer to read: tens of thousands of warnings.)
            if all_read && (ended.0.get()).is_some_and(|at| at.elapsed() >= LEFT_OPEN) {
                break;
            }
            let runs = exited.is_none();
            let asks = runs && !boxed && terminal == Terminal::Written && stopped_to_ask(&child);
            if asks || step(None) {
                if runs {
                    end(&mut child);
                }
                return Ok(Ended::Over(Over { asks }));
            }
            asked = Instant::now();
        }
    }
    let_go(&mut child);
    let status = match exited {
        Some(status) => status,
        None => child.wait().map_err(cargo_missing)?,
    };
    drop((ended, with_us));
    // What `sh` says when there is no such program.
    if status.code() == Some(127) && !heard && !boxed {
        return Err(cargo_missing(std::io::ErrorKind::NotFound.into()));
    }
    Ok(Ended::Exited(status, err_thread))
}

/// All that `cmd`, a cargo that builds nothing, says up to its end. With
/// `said`, it is asked for its progress bar there.
fn output(
    mut cmd: Command,
    said: Option<Said>,
    terminal: Terminal,
    give_up: &mut dyn FnMut() -> bool,
) -> Result<Result<Output, Over>, Failure> {
    if said.is_some() {
        with_bar(&mut cmd);
    }
    let whole = |lines: &mut dyn Iterator<Item = String>| {
        let mut all = Vec::new();
        for line in lines {
            all.extend_from_slice(line.as_bytes());
            all.push(b'\n');
        }
        all
    };
    let errors = |child: &mut Child, end: &End| {
        let stderr = up_to_its_end(child, end);
        std::thread::spawn(move || match said {
            Some(said) => whole(&mut lines_without_bars(stderr, said)),
            None => whole(&mut lossy_lines(stderr)),
        })
    };
    let mut stdout = Vec::new();
    let ended = attend(cmd, false, terminal, errors, &mut |line| match line {
        Some(line) => {
            stdout.extend_from_slice(line.as_bytes());
            false
        }
        None => give_up(),
    })?;
    Ok(match ended {
        Ended::Exited(status, stderr) => Ok(Output {
            status,
            stdout,
            stderr: stderr.join().unwrap_or_default(),
        }),
        // Nothing it says is all.
        Ended::Told(_) => Err(Over { asks: false }),
        Ended::Over(over) => Err(over),
    })
}

/// All that `cmd` says, a cargo that has nobody to ask and may take minutes all
/// the same: rustup installs the toolchain of the project before it starts it.
/// `None` when `give_up` said to end it.
pub fn ask(
    cmd: Command,
    said: Option<Said>,
    give_up: &mut dyn FnMut() -> bool,
) -> Result<Option<Output>, Failure> {
    Ok(output(cmd, said, Terminal::None, give_up)?.ok())
}

/// What a cargo that `giong dev` starts has of the terminal that `giong dev`
/// was started from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Terminal {
    /// Cargo may have to ask for something there, such as the password of a
    /// git server. Nothing else may read there meanwhile.
    Asks,
    /// What it asks there it does not get: the kernel stops it, and it has to
    /// run again as one that [`Asks`](Terminal::Asks) ([`Outcome::asks`]). Few
    /// builds have to ask. A build script may write there.
    Written,
    /// None: `giong dev` runs in the background, or was started from none.
    /// What would ask a person says that it cannot ([`leashed_apart`]).
    None,
}

/// A cargo that `giong dev` can stop.
struct Started {
    child: Child,
    /// Stops it, with what it started.
    end: fn(&mut Child),
    /// For one that is not on a leash, which would keep it from reading at the
    /// terminal.
    with_us: Option<EndsWithUs>,
}

/// Starts `cmd`, a cargo in the sandbox if it is `boxed`, whose output is read.
fn begin(mut cmd: Command, boxed: bool, terminal: Terminal) -> std::io::Result<Started> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if boxed {
        // Nothing in it can ask at the terminal.
        return Ok(Started {
            child: start(in_a_group(&mut cmd))?,
            end: |child| stop(child, true),
            with_us: None,
        });
    }
    let held = match terminal {
        Terminal::Asks => None,
        Terminal::Written => Some(leashed(cmd.get_program(), Priority::Normal)),
        Terminal::None => Some(leashed_apart(cmd.get_program())),
    };
    let held = held.map(|held| start(&mut on_a_leash(&cmd, held)));
    if let Some(Ok(child)) = held {
        return Ok(Started {
            child,
            end: kill_tree,
            with_us: None,
        });
    }
    // Also without a `sh` to hold the leash.
    let child = start(&mut cmd)?;
    let with_us = Some(EndsWithUs::new(&child));
    Ok(Started {
        child,
        end: kill_family,
        with_us,
    })
}

/// `held`, which has the program of `cmd` on a leash ([`leashed`]), with all
/// that `cmd` was given, and its output read as that of `cmd`.
fn on_a_leash(cmd: &Command, mut held: Command) -> Command {
    held.args(cmd.get_args());
    for (name, value) in cmd.get_envs() {
        match value {
            Some(value) => held.env(name, value),
            None => held.env_remove(name),
        };
    }
    if let Some(dir) = cmd.get_current_dir() {
        held.current_dir(dir);
    }
    held.stdout(Stdio::piped()).stderr(Stdio::piped());
    held
}

/// Has cargo write the `Cargo.lock` that the workspace at `root` does not have
/// yet, as its first build would: it may fetch the index of the registry, and
/// the packages that are in git. When it fails, that build would too, for the
/// same reason. Run as a build is ([`run_for_service`]).
///
/// `cargo update --workspace` does what `cargo generate-lockfile` does where
/// there is no lock yet. Where cargo's `resolver.lockfile-path` keeps the lock
/// elsewhere there may be one, in which the second raises every version and the
/// first none.
///
/// It is given up after [`crate::store::LOCK_TIMEOUT`], but not while it may
/// ask: a person may take longer to answer, and the build would ask again.
pub fn write_lock(
    root: &Path,
    said: Option<Said>,
    terminal: Terminal,
    give_up: &mut dyn FnMut() -> bool,
) -> Result<Outcome, Failure> {
    let mut cmd = cargo();
    cmd.args(crate::store::WRITE_LOCK).current_dir(root);
    let began = Instant::now();
    let limit = (terminal != Terminal::Asks).then_some(crate::store::LOCK_TIMEOUT);
    let mut over = |_| limit.is_some_and(|limit| began.elapsed() >= limit) || give_up();
    let mut run = Running::new(root, "update", &[], &[], Build::default());
    run.said = said;
    run.watched(cmd, terminal, began, &mut over)
}

/// While it is held, a `SIGTERM` that ends the runner ends this cargo too
/// (Unix), which lets go of its lock on the build directory. What cargo
/// started comes to its own end; a git that asks for a password goes on asking.
struct EndsWithUs;

impl EndsWithUs {
    fn new(cargo: &Child) -> EndsWithUs {
        #[cfg(unix)]
        crate::unixproc::ends_with_us(crate::unixproc::A_BUILD, Some(cargo.id()));
        #[cfg(not(unix))]
        let _ = cargo;
        EndsWithUs
    }
}

impl Drop for EndsWithUs {
    fn drop(&mut self) {
        #[cfg(unix)]
        crate::unixproc::ends_with_us(crate::unixproc::A_BUILD, None);
    }
}

/// The files and directories in `list`, which cargo writes beside a program
/// (`app.d`), for make (`target/debug/app: a.rs b.sql`): what its build read
/// from disk but for the packages of a registry, with what `include_str!`
/// names and what a build script asked to be run again for. The watcher names
/// `/p/app/src/../../a.sql` as `/p/a.sql`, and so does this. A link behind the
/// last `..` keeps its name, since it may come to lead elsewhere.
pub fn files_read(list: &str, root: &Path) -> BTreeSet<PathBuf> {
    let mut read = BTreeSet::new();
    let named = |path: PathBuf| {
        let parts: Vec<Component> = path.components().collect();
        let Some(last) = parts.iter().rposition(|c| *c == Component::ParentDir) else {
            return path;
        };
        let (up, rest) = parts.split_at(last + 1);
        let mut named = watch::resolved(&up.iter().collect::<PathBuf>());
        named.extend(rest);
        named
    };
    for line in list.lines() {
        // The program's own path may have a colon in it (`C:\...`).
        let Some((_, files)) = line.split_once(": ") else {
            continue;
        };
        let mut path = String::new();
        // A space in a path has a backslash before it.
        for part in files.split_inclusive(' ') {
            match part.strip_suffix("\\ ") {
                Some(start) => {
                    path.push_str(start);
                    path.push(' ');
                }
                None => {
                    path.push_str(part.trim_end_matches(' '));
                    // Relative when `build.dep-info-basedir` is set.
                    read.insert(named(root.join(std::mem::take(&mut path))));
                }
            }
        }
    }
    read
}

/// `cmd`, a build in the sandbox, for [`kill_tree`]: it needs no leash, as it
/// ends when this process does ([`Build::cargo`]).
fn in_a_group(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    cmd.stdin(Stdio::null())
}

/// Ends a build, in the sandbox if it is `boxed`, with all that it started.
fn stop(child: &mut Child, boxed: bool) {
    if !boxed || !ends(child) {
        kill_tree(child);
    }
}

/// Has a build in the sandbox end, and waits until nothing of it is left: a
/// build script's process can be outside the group that [`kill_tree`] kills,
/// and the next build shall not find it at work. False when that takes longer
/// than it can.
fn ends(child: &mut Child) -> bool {
    #[cfg(unix)]
    crate::unixproc::terminate(child.id());
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        match child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            ended => return ended.is_ok(),
        }
    }
    false
}

/// Has `cmd`, a cargo, draw its progress bar, which it does on a terminal only,
/// and here it writes to a pipe. Wide, since the names it builds come last and
/// are cut first.
fn with_bar(cmd: &mut Command) {
    cmd.env("CARGO_TERM_PROGRESS_WHEN", "always")
        .env("CARGO_TERM_PROGRESS_WIDTH", "240")
        .env("CARGO_TERM_PROGRESS_TERM_INTEGRATION", "false");
}

/// One run of cargo, and what it has said so far.
struct Running<'a> {
    dir: &'a Path,
    subcommand: &'a str,
    args: &'a [String],
    env: &'a [(&'a str, &'a str)],
    sandbox: Build,
    /// Whether the outcome waits for cargo to exit ([`Running::told`]).
    to_the_end: bool,
    /// When a build that [`complete`](Self::complete) waits for is given up.
    until: Option<Instant>,
    /// Told what cargo says, and its progress bar, until cargo runs.
    said: Option<Said>,
    out: Outcome,
    /// The macros of others that had a say in it ([`Build::strangers`]).
    strangers: Vec<String>,
}

impl<'a> Running<'a> {
    fn new(
        dir: &'a Path,
        subcommand: &'a str,
        args: &'a [String],
        env: &'a [(&'a str, &'a str)],
        sandbox: Build,
    ) -> Running<'a> {
        Running {
            dir,
            subcommand,
            args,
            env,
            // What the sandbox refused is known when nothing runs in it any
            // more. And the line that says that the build is done can be a
            // macro's: cargo passes on what a compiler prints.
            to_the_end: sandbox.is_boxed(),
            until: None,
            said: None,
            sandbox,
            out: Outcome::default(),
            strangers: Vec::new(),
        }
    }

    fn command(&self) -> Command {
        let mut cmd = self.sandbox.cargo();
        if self.said.is_some() {
            with_bar(&mut cmd);
        }
        cmd.arg(self.subcommand)
            .arg(MESSAGE_FORMAT)
            .args(self.args)
            .envs(self.env.iter().copied())
            .current_dir(self.dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The unit tests build small projects inside `cargo test`: not with the
        // outer run's sanitizer flags or target directory.
        #[cfg(test)]
        crate::cmd::test::without_outer_build(&mut cmd);
        cmd
    }

    /// Up to cargo's exit, or up to the message that says all ([`Running::told`]).
    fn complete(mut self, show: fn(&str), start: Instant) -> Result<Outcome, Failure> {
        let mut child = self.command().spawn().map_err(cargo_missing)?;
        let ended = End::default();
        let boxed = self.sandbox.is_boxed();
        let err_thread = read_stderr(&mut child, &ended, show, None, boxed);
        let lines = stdout_lines(&mut child);
        loop {
            match lines.recv_timeout(ASK_EVERY) {
                Ok(line) => self.message(&line),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if self.told() {
                return self.leave(child, start);
            }
            if self.until.is_some_and(|t| Instant::now() >= t) {
                stop(&mut child, self.sandbox.is_boxed());
                self.out.given_up = true;
                return self.outcome(false, start);
            }
        }
        let status = child.wait().map_err(cargo_missing)?;
        drop(ended);
        self.finish(status, err_thread, start)
    }

    /// `cmd`, which is [`command`](Self::command) or another cargo in its place,
    /// run as [`run_for_service`] says.
    fn watched(
        mut self,
        cmd: Command,
        terminal: Terminal,
        start: Instant,
        give_up: &mut dyn FnMut(usize) -> bool,
    ) -> Result<Outcome, Failure> {
        let boxed = self.sandbox.is_boxed();
        let said = self.said.take();
        let errors = |child: &mut Child, end: &End| read_stderr(child, end, |_| {}, said, boxed);
        let ended = attend(cmd, boxed, terminal, errors, &mut |line| match line {
            Some(line) => {
                self.message(line);
                self.told()
            }
            None => give_up(self.out.compiled),
        })?;
        match ended {
            Ended::Exited(status, stderr) => self.finish(status, stderr, start),
            Ended::Told(child) => self.leave(child, start),
            Ended::Over(over) => Ok(self.given_up(over, start)),
        }
    }

    /// Whether cargo's messages have said all there is to say about the build.
    /// The reason of a failure that no compiler error names (a build script that
    /// ends with an error) is on cargo's standard error, which ends when cargo
    /// does.
    fn told(&self) -> bool {
        match self.out.finished {
            _ if self.to_the_end => false,
            Some(true) => true,
            Some(false) => (self.out.findings.iter()).any(|f| f.severity == Severity::Error),
            None => false,
        }
    }

    /// Gives the outcome of a build that is [`told`](Self::told) without
    /// waiting for cargo to exit. What it still does takes some 10 ms, in which
    /// the service can start: it writes the list of the binary's sources, lets go
    /// of its lock and frees its memory. What it wrote to standard error is left
    /// out of the outcome.
    fn leave(self, mut child: Child, start: Instant) -> Result<Outcome, Failure> {
        let ok = self.out.finished == Some(true);
        let mut out = self.outcome(ok, start)?;
        out.leaving = Some(std::thread::spawn(move || {
            // First off its leash: `wait` closes the standard input it hangs on.
            let_go(&mut child);
            let _ = child.wait();
        }));
        Ok(out)
    }

    fn message(&mut self, line: &str) {
        if let Ok(v) = giong_json::parse(line) {
            absorb(&v, self.dir, &self.sandbox, &mut self.out);
            self.strangers
                .extend(self.sandbox.strangers(std::iter::once(&v)));
        }
    }

    /// Of a build that was given up: only what no build needs, if the sandbox
    /// refused that before. All else is older than the files.
    fn given_up(mut self, over: Over, start: Instant) -> Outcome {
        self.out.over();
        let refused = self.sandbox.alarms();
        let mut out = Outcome {
            alarms: refused.clone(),
            scripts_until: self.out.scripts_until,
            given_up: true,
            asks: over.asks,
            took: start.elapsed(),
            ..Outcome::default()
        };
        put_refused(&mut out, refused);
        out
    }

    fn finish(
        mut self,
        status: ExitStatus,
        stderr: Stderr,
        start: Instant,
    ) -> Result<Outcome, Failure> {
        (self.out.stderr_tail, self.out.manifest) = stderr.join().unwrap_or_default();
        self.outcome(status.success(), start)
    }

    /// The outcome, once cargo has said all of it: `ok` if the build succeeded.
    fn outcome(self, ok: bool, start: Instant) -> Result<Outcome, Failure> {
        let Running {
            subcommand,
            args,
            sandbox,
            mut out,
            strangers,
            ..
        } = self;
        out.ok = ok;
        out.took = start.elapsed();
        if !strangers.is_empty() {
            // The words stay, as the compiler's; an edit would be taken for
            // something giong stands for (`"fixable": true`).
            for f in &mut out.findings {
                f.edits.clear();
                f.fixable = false;
            }
        }
        if sandbox.is_boxed() {
            let refused = sandbox.refused();
            // Each one failed cargo already, but for a log that is gone.
            out.ok &= refused.is_empty();
            out.alarms = sandbox.alarms();
            put_refused(&mut out, refused);
        }
        // `cargo test` and `cargo bench` name programs that nothing here starts.
        let said = std::mem::take(&mut out.executables);
        if out.ok && subcommand == "build" {
            let release = args.iter().any(|a| a == "--release");
            out.executables = sandbox.programs(if release { "release" } else { "debug" }, said)?;
        }
        let said_why = out.findings.iter().any(|f| f.severity == Severity::Error);
        if !out.ok && !said_why && !out.given_up {
            let failed = cargo_failed(&out.stderr_tail);
            // Nothing is fetched in the sandbox.
            out.findings
                .push(if sandbox.is_boxed() && !is_of_the_machine(&failed.fix) {
                    failed.fix(IN_THE_SANDBOX)
                } else {
                    failed
                });
        }
        Ok(out)
    }
}

/// The outcome of a build that did not begin, since the cargo that was asked
/// about the project before it ([`ask`]) failed and wrote `said` to its standard
/// error. It is told as by the build's own cargo, with the place and all the
/// reason, and as without a sandbox: whether there is one is not known.
pub fn not_begun(said: &[u8]) -> Outcome {
    ended_early(said, None)
}

/// What to do about a cargo that failed in the sandbox.
const IN_THE_SANDBOX: &str =
    "fix what cargo reports (cargo run by hand builds outside the sandbox)";

/// What to do about a crate that cargo does not get there.
pub const FETCH: &str =
    "run cargo fetch while there is a network: in the sandbox giong asks cargo about all that the \
     project names, also crates that this build does not use; or, if you trust the crates that it \
     uses, build with --no-sandbox";

/// The outcome of a build that never was one, since cargo cannot read a
/// manifest or get a dependency, or not in time: as when the build's own cargo
/// says so.
fn no_build(why: Unready) -> Result<Outcome, Failure> {
    match why {
        Unready::Cargo(said) => {
            let lacks = String::from_utf8_lossy(&said).contains(buildbox::NO_DOWNLOAD);
            let fix = if lacks { FETCH } else { IN_THE_SANDBOX };
            Ok(ended_early(&said, Some(fix)))
        }
        Unready::Late => Ok(Outcome::ended()),
        Unready::Failure(f) => Err(f),
    }
}

/// The outcome of a cargo that wrote `said` to its standard error and ended
/// before it built anything.
fn ended_early(said: &[u8], fix: Option<&str>) -> Outcome {
    // A manifest that cargo cannot read is shown in it, and may be another's.
    let (stderr_tail, manifest) = read_lines(said, |_| {}, None, true);
    let failed = cargo_failed(&stderr_tail);
    Outcome {
        findings: vec![match fix {
            Some(fix) if !is_of_the_machine(&failed.fix) => failed.fix(fix),
            _ => failed,
        }],
        stderr_tail,
        manifest,
        ..Outcome::default()
    }
}

/// The last lines of cargo's standard error, and its warnings about a
/// manifest among them.
type Stderr = std::thread::JoinHandle<(Vec<String>, Vec<Finding>)>;

/// Reads it to its end, with each line given to `show` as it comes. The build
/// script that failed, or one with a warning, is in there word for word, and
/// one in the sandbox (`boxed`) shall not steer the terminal.
fn read_stderr(
    child: &mut Child,
    end: &End,
    show: fn(&str),
    said: Option<Said>,
    boxed: bool,
) -> Stderr {
    let stderr = up_to_its_end(child, end);
    std::thread::spawn(move || read_lines(stderr, show, said, boxed))
}

fn read_lines<'a>(
    stderr: impl std::io::Read + 'a,
    show: fn(&str),
    said: Option<Said>,
    boxed: bool,
) -> (Vec<String>, Vec<Finding>) {
    let mut tail: Vec<String> = Vec::new();
    let mut manifest = ManifestWarnings::default();
    let safe = move |text: String| if boxed { coloured(&text) } else { text };
    let lines: Box<dyn Iterator<Item = String> + 'a> = match said {
        Some(mut said) => {
            let said = move |text: &str| {
                if !boxed || is_said_offline(text) {
                    said(&safe(text.to_string()));
                }
            };
            Box::new(lines_without_bars(stderr, Box::new(said)))
        }
        None => Box::new(lossy_lines(stderr)),
    };
    for line in lines.map(safe) {
        show(&line);
        manifest.line(&line);
        tail.push(line);
        if tail.len() > 40 {
            tail.remove(0);
        }
    }
    (tail, manifest.finish())
}

/// Whether `text` is of what cargo does in the sandbox, where it is offline:
/// its bar, or that it waits for another cargo. A line there of a download is a
/// macro's.
fn is_said_offline(text: &str) -> bool {
    let text = strip_ansi(text);
    let text = text.trim_start();
    text.starts_with("Building [") || text.starts_with("Blocking ")
}

/// Puts what the build sandbox refused first, in place of the compiler
/// messages that say so: those can be a macro's, about some other crate.
fn put_refused(out: &mut Outcome, refused: Vec<Finding>) {
    let codes = [Code::BUILD_REFUSED, Code::BUILD_SANDBOX].map(|c| c.to_string());
    let mut i = 0;
    while i < out.findings.len() {
        if codes.iter().any(|c| out.findings[i].title.starts_with(c)) {
            out.findings.remove(i);
            out.rendered.remove(i);
        } else {
            i += 1;
        }
    }
    for f in refused.into_iter().rev() {
        let mut text = format!("error: {}: {}\n", f.code, f.title);
        if !f.detail.is_empty() {
            text.push_str(&format!("  {}\n", f.detail));
        }
        text.push_str(&format!("  fix: {}\n\n", f.fix));
        out.rendered.insert(0, text);
        out.findings.insert(0, f);
    }
}

/// cargo failed before the compiler said anything, by the last lines of its
/// stderr: a manifest error, a dependency that cannot be fetched, a build
/// script that stopped.
fn cargo_failed(stderr: &[String]) -> Finding {
    let tail: Vec<String> = stderr.iter().map(|l| strip_ansi(l)).collect();
    let from = start_of_error(&tail);
    let (before, said) = tail.split_at(from.unwrap_or(0));
    // git, and the ssh it starts, say themselves why they could not fetch,
    // before cargo says that they could not. When it says something else, git
    // was answered the next time it asked. Once, however often cargo tried.
    let fetch = manifest_place(said).is_none() && said.iter().any(|l| is_of_a_fetch(l));
    let mut why: Vec<&String> = Vec::new();
    for line in before.iter().filter(|l| fetch && is_of_git(l)) {
        if !why.contains(&line) {
            why.push(line);
        }
    }
    let fix = if why.iter().any(|l| wants_a_person(l)) {
        ASK_GIT_YOURSELF.to_string()
    } else if said
        .iter()
        .any(|l| l.contains("failed to authenticate when "))
    {
        HAVE_GIT_ASK.to_string()
    } else if let Some(fix) = said.iter().find_map(|l| of_the_toolchain(l)) {
        fix
    } else {
        "fix what cargo reports (run the same cargo command by hand to see all of it)".into()
    };
    let title = said
        .iter()
        .find(|l| l.contains("error"))
        .map_or("cargo failed", String::as_str);
    let finding = Finding::new(Code::CARGO_FAILED, Severity::Error, title)
        .detail(
            why.into_iter()
                .chain(said)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .fix(fix);
    match manifest_place(said) {
        Some((file, line, column)) => finding.at(file, line, column),
        None => finding,
    }
}

/// What to do about a toolchain of which rustup has only a part, or that it
/// could not install, by the `line` that it then has in place of rustc's or
/// cargo's words. (A build script could write one, so the name in it is looked
/// at.)
///
/// - `error: missing manifest in toolchain '1.99.0-x86_64-...'`: an install that
///   was ended, with which rustup does not go on by itself.
/// - `error: the 'cargo' binary, normally provided by the 'cargo' component, is
///   not applicable to the '1.99.0-x86_64-...' toolchain`: two installs at once,
///   one of which took away what the other had. To rustup it is complete.
pub fn of_the_toolchain(line: &str) -> Option<String> {
    let name_after = |before: &str| {
        let (_, name) = line.split_once(before)?;
        let (name, _) = name.split_once('\'')?;
        let of_a_name = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        let starts = name.starts_with(|c: char| c.is_ascii_alphanumeric());
        (starts && name.chars().all(of_a_name)).then_some(name)
    };
    if let Some(name) = name_after("missing manifest in toolchain '") {
        return Some(format!(
            "{INSTALL}{name}: an install of it was ended before it was done; but when another \
             cargo or rustup installs it just now (an editor's), only wait for that"
        ));
    }
    let said = line.strip_prefix("error: ")?;
    // (`cargo.exe` on Windows.)
    let lacks = |tool: &str| {
        let rest = said
            .strip_prefix("the '")
            .and_then(|s| s.strip_prefix(tool));
        rest.is_some_and(|r| {
            r.strip_prefix(".exe")
                .unwrap_or(r)
                .starts_with("' binary, ")
        })
    };
    if lacks("cargo") || lacks("rustc") {
        let name = name_after(" is not applicable to the '")?;
        return Some(format!(
            "{UNINSTALL}{name}: a part of it is missing, as after two installs at once, and rustup \
             installs all of it for the next build"
        ));
    }
    let failed = [
        "could not download file from '",
        "component download failed for ",
        "failed to install component: ",
    ];
    failed
        .iter()
        .any(|f| said.starts_with(f))
        .then(|| NO_INSTALL.to_string())
}

const INSTALL: &str = "run rustup toolchain install ";
const UNINSTALL: &str = "run rustup toolchain uninstall ";
const NO_INSTALL: &str =
    "rustup could not install the toolchain that the project names: see that there is a network, \
     and that no other cargo or rustup (an editor's) installs it just now";

/// Where the error begins that cargo ended with. What it was doing before
/// (`Updating crates.io index`, `Compiling thiserror v2.0.17`) says nothing of
/// it, and not each line that starts with `error` is that one:
///
/// - git has lines that start so too.
/// - Cargo shows the mistake in each Cargo.toml that it finds in a git
///   repository, in a test's of the package as well, and goes on without that
///   one. It is the cause only when cargo says next that it could not get the
///   package.
pub(crate) fn start_of_error(said: &[String]) -> Option<usize> {
    let errors = (0..said.len()).filter(|i| said[*i].starts_with("error") && !is_of_git(&said[*i]));
    let errors: Vec<usize> = errors.collect();
    let end = |n: usize| errors.get(n + 1).copied().unwrap_or(said.len());
    let mistake = |n: usize| manifest_place(&said[errors[n]..end(n)]).is_some();
    let fetch = (0..errors.len()).rfind(|n| is_of_a_fetch(&said[errors[*n]]));
    let last = fetch
        .or((0..errors.len()).find(|n| !mistake(*n)))
        .or(errors.len().checked_sub(1))?;
    // Nothing that cargo or git did stands between the mistake and the rest.
    let next = |n: &usize| {
        let mut lines = said[errors[*n]..errors[*n + 1]].iter();
        mistake(*n) && !lines.any(|l| is_status(l) || is_of_git(l))
    };
    let first = match fetch.is_some() || mistake(last) {
        true => (0..last).rev().take_while(next).last(),
        false => None,
    };
    Some(errors[first.unwrap_or(last)])
}

/// Whether cargo says in `line` what it is doing: `   Compiling syn v2.0.1`.
fn is_status(line: &str) -> bool {
    line.starts_with("    ") && line.trim_start().starts_with(char::is_uppercase)
}

/// What to do when git could not fetch for want of a password or a key: what is
/// fetched once is not asked for again.
pub const ASK_GIT_YOURSELF: &str =
    "run cargo fetch once in a terminal and answer git there, or give git a credential helper, or \
     ssh a key";

/// [`ASK_GIT_YOURSELF`] for the git that is part of cargo, which asks nobody.
const HAVE_GIT_ASK: &str =
    "give git a credential helper, or ssh-agent a key; or set net.git-fetch-with-cli = true in \
     cargo's configuration: the git command then asks for the password";

/// Whether `fix` is what to do for want of a password, a key or a toolchain: no
/// change of the code mends that.
pub fn is_of_the_machine(fix: &str) -> bool {
    [ASK_GIT_YOURSELF, HAVE_GIT_ASK, NO_INSTALL].contains(&fix)
        || [INSTALL, UNINSTALL].iter().any(|run| fix.starts_with(run))
}

/// Whether `line` is cargo saying that it could not get a package, or an index
/// of them.
fn is_of_a_fetch(line: &str) -> bool {
    [
        "failed to get `",
        "failed to load source",
        "nable to update ",
        "failed to fetch",
        "failed to clone",
        "failed to update submodule",
        "failed to download",
        "`git fetch ",
    ]
    .iter()
    .any(|said| line.contains(said))
}

/// Whether `line` is git, or ssh, saying that it could not ask a person for a
/// password, or that the server took none of what it got.
fn wants_a_person(line: &str) -> bool {
    [
        "fatal: could not read Username",
        "fatal: could not read Password",
        "fatal: Authentication failed",
        "Host key verification failed",
    ]
    .iter()
    .any(|start| line.starts_with(start))
        || line.contains(": Permission denied (")
}

/// Whether git, the ssh it started, or their server said `line`, of something
/// other than how far it is (`remote: Counting objects:  20% (1/5)`).
pub(crate) fn is_of_git(line: &str) -> bool {
    if let Some(server) = line.strip_prefix("remote: ") {
        return !(server.contains(" objects: ") || server.starts_with("Total "));
    }
    [
        // GitHub over ssh: `ERROR: Repository not found.`
        "ERROR: ",
        "error: RPC failed",
        "error: cannot run ",
        "error: unable to read askpass response",
        "fatal: ",
        "ssh: ",
        "Host key verification failed",
    ]
    .iter()
    .any(|start| line.starts_with(start))
        || line.contains(": Permission denied (")
        // `error: 1042 bytes of body are still expected`
        || (line.starts_with("error: ") && line.ends_with(" are still expected"))
}

/// Cargo's warnings about a manifest, from its stderr: a block that starts
/// with `warning: ` and points at a `Cargo.toml` line (` --> Cargo.toml:7:1`),
/// up to the next message or status line.
#[cfg(test)]
fn manifest_findings(lines: impl Iterator<Item = String>) -> Vec<Finding> {
    let mut m = ManifestWarnings::default();
    for l in lines {
        m.line(&l);
    }
    m.finish()
}

/// The place in a `Cargo.toml` that a message of cargo points at.
fn manifest_place(message: &[String]) -> Option<(String, u32, u32)> {
    message.iter().find_map(|l| {
        let at = l.trim_start().strip_prefix("--> ")?;
        let mut parts = at.rsplitn(3, ':');
        let column: u32 = parts.next()?.trim().parse().ok()?;
        let line: u32 = parts.next()?.parse().ok()?;
        let file = parts.next()?;
        (file == "Cargo.toml" || file.ends_with("/Cargo.toml") || file.ends_with("\\Cargo.toml"))
            .then(|| (file.to_string(), line, column))
    })
}

#[derive(Default)]
struct ManifestWarnings {
    /// The lines of the warning being read.
    block: Vec<String>,
    found: Vec<Finding>,
}

impl ManifestWarnings {
    fn line(&mut self, line: &str) {
        let line = strip_ansi(line);
        let status = is_status(&line);
        if line.starts_with("warning: ") || line.starts_with("error") || status {
            self.end();
        }
        // "warning: `x` (manifest) generated 1 warning" sums up: not one.
        let starts = line.starts_with("warning: ") && !line.contains(" generated ");
        if starts || (!self.block.is_empty() && !status) {
            self.block.push(line);
        }
    }

    fn end(&mut self) {
        let block = std::mem::take(&mut self.block);
        let Some(first) = block.first() else { return };
        let Some((file, line, column)) = manifest_place(&block) else {
            return;
        };
        let text = first.trim_start_matches("warning: ").to_string();
        // "= note: `cargo::unused_dependencies` is set to `warn` by default"
        let lint = block.iter().find_map(|l| {
            let rest = l.trim_start().strip_prefix("= note: `")?;
            let (name, _) = rest.split_once('`')?;
            name.starts_with("cargo::").then(|| name.to_string())
        });
        let title = match lint {
            Some(lint) => format!("{text} [{lint}]"),
            None => text,
        };
        let fix = block
            .iter()
            .find_map(|l| l.trim_start().strip_prefix("help: "))
            .map_or_else(
                || "cargo's message above says what to change in the manifest".to_string(),
                |h| format!("{h} (in {file})"),
            );
        self.found.push(
            Finding::new(Code::COMPILER_WARNING, Severity::Warning, title)
                .detail(block.join("\n").trim_end().to_string())
                .fix(fix)
                .at(file, line, column),
        );
    }

    fn finish(mut self) -> Vec<Finding> {
        self.end();
        self.found
    }
}

/// The lines of a stream, any bytes that are not UTF-8 replaced: a build script
/// or a test may print anything, and a reader that stopped at the first such line would
/// leave it writing into a closed pipe.
pub(crate) fn lossy_lines(stream: impl std::io::Read) -> impl Iterator<Item = String> {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    std::iter::from_fn(move || {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    buf.pop();
                    if buf.ends_with(b"\r") {
                        buf.pop();
                    }
                }
                Some(String::from_utf8_lossy(&buf).into_owned())
            }
        }
    })
}

/// [`lossy_lines`] of cargo's standard error when it draws its progress bar
/// there, without the bar. Cargo ends each bar with a carriage return and
/// writes the next bar, or a line, over it, as in
/// `Building [==>   ] 3/10: serde\r   Compiling syn v2.0.1\n`. `said` gets
/// the bars and the lines, each as soon as it is there.
fn lines_without_bars(stream: impl std::io::Read, mut said: Said) -> impl Iterator<Item = String> {
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    std::iter::from_fn(move || loop {
        let (used, end) = match reader.fill_buf() {
            Ok(bytes) => match bytes.iter().position(|b| matches!(b, b'\r' | b'\n')) {
                Some(at) => {
                    line.extend_from_slice(&bytes[..at]);
                    (at + 1, Some(bytes[at]))
                }
                None => {
                    line.extend_from_slice(bytes);
                    (bytes.len(), None)
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => (0, None),
        };
        reader.consume(used);
        if end.is_none() && used > 0 {
            continue;
        }
        if end.is_none() && line.is_empty() {
            return None;
        }
        let text = String::from_utf8_lossy(&std::mem::take(&mut line)).into_owned();
        said(&text);
        if end != Some(b'\r') {
            return Some(text);
        }
        // The end of a line that a program of Windows wrote, not of a bar:
        // only the next byte says, and it may be a long time coming.
        if reader.fill_buf().is_ok_and(|next| next.starts_with(b"\n")) {
            reader.consume(1);
            return Some(text);
        }
    })
}

/// One JSON message of cargo, about the project in `dir`.
fn absorb(v: &Value, dir: &Path, sandbox: &Build, out: &mut Outcome) {
    // `path+file:///p/shared#0.1.0`; before Cargo 1.77, `shared 0.1.0
    // (path+file:///p/shared)`.
    let id = v["package_id"].as_str().unwrap_or("");
    let from_disk = id.starts_with("path+file:") || id.contains("(path+file:");
    if let Some(manifest) = v["manifest_path"].as_str().filter(|_| from_disk) {
        if let Some(dir) = Path::new(manifest).parent() {
            if !out.local.contains(dir) && sandbox.is_read_from_disk(dir) {
                out.local.insert(dir.to_path_buf());
            }
        }
    }
    match v["reason"].as_str() {
        Some("build-finished") => {
            out.finished = v["success"].as_bool();
            out.over();
        }
        Some("build-script-executed") if from_disk => {
            out.scripts.remove(id);
            out.scripts_until = Some(SystemTime::now());
        }
        Some("compiler-message") => {
            if let Some((mut finding, rendered)) = diagnostic(&v["message"], dir) {
                if !finding.edits.iter().all(|e| sandbox.may_edit(v, dir, e)) {
                    finding = finding.edits(Vec::new());
                }
                // Errors first, in the order they came; `rendered` stays
                // parallel to `findings`.
                let at = if finding.severity == Severity::Error {
                    out.errors += 1;
                    out.errors - 1
                } else {
                    out.findings.len()
                };
                out.findings.insert(at, finding);
                out.rendered.insert(at, rendered);
            }
        }
        Some("compiler-artifact") => {
            // A build script is a part of its crate, not one of its own.
            let script = v["target"]["kind"][0] == "custom-build";
            if script && from_disk {
                out.scripts.insert(id.to_string());
            }
            if v["fresh"] == false && !script {
                out.compiled += 1;
            }
            if let Some(exe) = v["executable"].as_str() {
                let name = v["target"]["name"].as_str().unwrap_or("").to_string();
                out.executables.push((PathBuf::from(exe), name));
            }
        }
        _ => {}
    }
}

/// A rustc or clippy diagnostic as a finding (errors and warnings; notes and
/// the "aborting due to" summary are left out).
pub fn diagnostic(m: &Value, dir: &Path) -> Option<(Finding, String)> {
    let level = m["level"].as_str()?;
    let severity = match level {
        "error" | "error: internal compiler error" => Severity::Error,
        "warning" => Severity::Warning,
        _ => return None,
    };
    // A macro may have worded it, and all that is below it.
    let text = plain(m["message"].as_str().unwrap_or(""));
    if text.starts_with("aborting due to")
        || text.ends_with("warnings emitted")
        || text.ends_with("warning emitted")
    {
        return None;
    }
    let lint = plain(m["code"]["code"].as_str().unwrap_or(""));
    let code = if severity == Severity::Error {
        Code::BUILD_FAILED
    } else if lint.starts_with("clippy::") {
        Code::LINT
    } else {
        Code::COMPILER_WARNING
    };
    let rendered = coloured(m["rendered"].as_str().unwrap_or(&text));
    let shown = strip_ansi(&rendered);
    let title = if lint.is_empty() {
        text.clone()
    } else {
        format!("{text} [{lint}]")
    };
    let mut f = Finding::new(code, severity, title).detail(shown.trim_end().to_string());
    f = f.fix(if lint.starts_with('E') {
        format!(
            "rustc --explain {lint} explains it; the compiler's message above says what to change"
        )
    } else if lint.starts_with("clippy::") {
        // The link clippy itself prints names the docs of the clippy that ran.
        let link = clippy_link(&shown).unwrap_or_else(|| {
            format!(
                "https://rust-lang.github.io/rust-clippy/master/#{}",
                lint.trim_start_matches("clippy::")
            )
        });
        format!("follow clippy's suggestion ({link})")
    } else {
        "the compiler's message above says what to change".to_string()
    });
    let spans = m["spans"].as_array().cloned().unwrap_or_default();
    if let Some(span) = spans.iter().find(|s| s["is_primary"] == true) {
        let file = span["file_name"].as_str().unwrap_or("");
        f = f.at(
            file.replace(steers, "?"),
            span["line_start"].as_u64().unwrap_or(1) as u32,
            span["column_start"].as_u64().unwrap_or(1) as u32,
        );
    }
    // Machine-applicable suggestions become edits giong fix can apply.
    let mut edits = Vec::new();
    collect_edits(m, dir, &mut edits);
    if !edits.is_empty() {
        f = f.edits(edits);
    }
    Some((f, rendered))
}

/// The lint's documentation link in clippy's message, for the version that ran.
fn clippy_link(rendered: &str) -> Option<String> {
    let at = rendered.find("https://rust-lang.github.io/rust-clippy/")?;
    let link: String = rendered[at..]
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | '>' | '`'))
        .collect();
    Some(link)
}

/// A file cargo names relative to the workspace, or under it. A rooted path
/// counts as absolute everywhere: on Windows `/home/u/x.rs` has a root but no
/// drive, and `is_absolute` alone would take it for a project file.
fn in_project(path: &Path, dir: &Path) -> bool {
    use std::path::Component;
    if path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let rooted = path
        .components()
        .next()
        .is_some_and(|c| matches!(c, Component::RootDir | Component::Prefix(_)));
    !rooted || path.starts_with(dir)
}

fn collect_edits(m: &Value, dir: &Path, edits: &mut Vec<Edit>) {
    for s in m["spans"].as_array().into_iter().flatten() {
        if s["suggestion_applicability"] == "MachineApplicable" {
            if let (Some(file), Some(start), Some(end), Some(rep)) = (
                s["file_name"].as_str(),
                s["byte_start"].as_u64(),
                s["byte_end"].as_u64(),
                s["suggested_replacement"].as_str(),
            ) {
                // Only files of the project, never of a dependency.
                if !in_project(Path::new(file), dir) {
                    continue;
                }
                edits.push(Edit {
                    file: file.to_string(),
                    start: start as usize,
                    end: end as usize,
                    replacement: rep.to_string(),
                });
            }
        }
    }
    for child in m["children"].as_array().into_iter().flatten() {
        collect_edits(child, dir, edits);
    }
}

/// Whether `c` steers a terminal, or turns the text behind it around (the
/// characters of Unicode for that, which rustc replaces too where it shows
/// source).
pub fn steers(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `s` with nothing in it that a terminal obeys but colours, line ends and
/// tabs: what a build says can hold the words of any crate in it, which a
/// macro panicked with or a build script printed. A whole escape sequence
/// goes, and `?` stands for any other character that steers, so what is left
/// of a broken sequence is plain text. What rustc writes stays as it is.
pub fn harmless(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(steers) {
        let (before, from) = rest.split_at(i);
        out.push_str(before);
        let (len, stays) = match from.as_bytes() {
            [b'\n' | b'\t', ..] => (1, true),
            [b'\r', b'\n', ..] => (2, true),
            _ => sequence(from).unwrap_or((0, false)),
        };
        if stays {
            out.push_str(&from[..len]);
        } else if len == 0 {
            out.push('?');
        }
        let first = from.chars().next().map_or(0, char::len_utf8);
        rest = &from[len.max(first)..];
    }
    out.push_str(rest);
    out
}

/// The length of the escape sequence that `s` begins with, when all of it is
/// there, and whether it is a colour (`ESC [ 1;31 m`). It is one that ends in
/// a letter, or a command with a text (`ESC ] 0;title BEL`).
fn sequence(s: &str) -> Option<(usize, bool)> {
    let (kind, body) = s.strip_prefix('\u{1b}')?.as_bytes().split_first()?;
    match kind {
        b'[' => {
            let end = body.iter().position(|b| !(0x20..=0x3f).contains(b))?;
            let colour = |b: &u8| b.is_ascii_digit() || matches!(b, b';' | b':');
            (0x40..=0x7e)
                .contains(&body[end])
                .then(|| (end + 3, body[end] == b'm' && body[..end].iter().all(colour)))
        }
        b']' => {
            let end = body.iter().position(u8::is_ascii_control)?;
            match body[end..] {
                [7, ..] => Some((end + 3, false)),
                [0x1b, b'\\', ..] => Some((end + 4, false)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// [`harmless`], for a text that is shown with its colours: they end with it.
pub fn coloured(s: &str) -> String {
    let mut out = harmless(s);
    let left_on = out.rfind("\u{1b}[").is_some_and(|i| {
        let last = &out[i + 2..];
        !last.starts_with("0m") && !last.starts_with('m')
    });
    if left_on {
        out.push_str("\u{1b}[0m");
    }
    out
}

/// [`harmless`], for a text that is shown without colours.
pub fn plain(s: &str) -> String {
    strip_ansi(&harmless(s))
}

/// Removes ANSI colour sequences.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use giong_json::json;

    #[test]
    fn a_target_directory_is_made_as_cargo_makes_it() {
        let top = std::env::temp_dir().join(format!("giong-cli-made-{}", std::process::id()));
        let dir = top.join("of/a/build");
        as_cargo_makes(&dir).unwrap();
        let tag = || std::fs::read_to_string(dir.join("CACHEDIR.TAG"));
        assert!(tag()
            .unwrap()
            .starts_with("Signature: 8a477f597d28d172789f06886806bc55\n# "));
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let attributes = |p: &Path| std::fs::metadata(p).unwrap().file_attributes();
            assert_ne!(attributes(&dir) & 0x2000, 0, "in the search index");
            // What it is made for: cargo's own way is not open to it while
            // somebody has a file in there open.
            let open = std::fs::File::open(dir.join("CACHEDIR.TAG")).unwrap();
            let e = std::fs::rename(&dir, top.join("other")).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
            drop(open);
        }
        // One that is there stays as it is.
        std::fs::remove_file(dir.join("CACHEDIR.TAG")).unwrap();
        as_cargo_makes(&dir).unwrap();
        assert!(tag().is_err());
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn diagnostics_become_findings_with_edits() {
        let m = json!({
            "level": "warning",
            "message": "unused variable: `x`",
            "code": {"code": "unused_variables"},
            "rendered": "\u{1b}[33mwarning\u{1b}[0m: unused variable: `x`\n --> src/main.rs:2:9\n",
            "spans": [{"file_name": "src/main.rs", "line_start": 2, "column_start": 9,
                       "is_primary": true, "byte_start": 20, "byte_end": 21,
                       "suggestion_applicability": null, "suggested_replacement": null}],
            "children": [{"level": "help", "message": "prefix it", "spans": [
                {"file_name": "src/main.rs", "byte_start": 20, "byte_end": 21, "is_primary": true,
                 "suggestion_applicability": "MachineApplicable", "suggested_replacement": "_x"}]}]
        });
        let (f, rendered) = diagnostic(&m, Path::new("/p")).unwrap();
        assert_eq!(f.severity, Severity::Warning);
        assert_eq!(f.code, Code::COMPILER_WARNING);
        assert_eq!(f.title, "unused variable: `x` [unused_variables]");
        assert!(f.detail.starts_with("warning: unused variable"));
        assert_eq!(f.place.as_ref().unwrap().line, 2);
        assert!(f.fixable);
        assert_eq!(f.edits[0].replacement, "_x");
        assert!(rendered.contains('\u{1b}'));
    }

    #[test]
    fn errors_come_first_and_summaries_are_dropped() {
        let mut out = Outcome::default();
        let warn = json!({"reason": "compiler-message", "message": {"level": "warning", "message": "w", "spans": []}});
        let err = json!({"reason": "compiler-message", "message": {"level": "error", "message": "mismatched types", "code": {"code": "E0308"}, "spans": []}});
        let summary = json!({"reason": "compiler-message", "message": {"level": "error", "message": "aborting due to 1 previous error", "spans": []}});
        let exe = json!({"reason": "compiler-artifact", "executable": "/p/target/debug/app", "target": {"name": "app"}});
        for v in [&warn, &err, &summary, &exe] {
            absorb(v, Path::new("/p"), &Build::default(), &mut out);
        }
        assert_eq!(out.findings.len(), 2);
        assert_eq!(out.findings[0].title, "mismatched types [E0308]");
        assert!(out.findings[0].fix.contains("rustc --explain E0308"));
        assert_eq!(
            out.executables,
            [(PathBuf::from("/p/target/debug/app"), "app".to_string())]
        );
    }

    #[test]
    fn incremental_builds_come_back_unless_the_user_turned_them_off() {
        let asks = |vars: &[(&str, &str)], file: &str| {
            let env = |key: &str| {
                let var = vars.iter().find(|(k, _)| *k == key);
                var.map(|(_, v)| v.to_string())
            };
            let asks = |profiles| only_ci_says_so(&env, std::iter::once(file.into()), profiles);
            // Nothing below is about the tests alone.
            assert_eq!(asks(FOR_DEV), asks(FOR_TESTS), "{vars:?} {file}");
            asks(FOR_DEV)
        };
        assert!(!asks(&[], ""));
        // Cargo takes any value for a CI, an empty one too.
        for ci in ["1", "true", "false", ""] {
            assert!(asks(&[("CI", ci)], ""), "CI={ci:?}");
        }
        assert!(asks(&[("CI", "1")], "[profile.dev]\nincremental = true\n"));
        assert!(!asks(
            &[("CI", "1")],
            "[profile.dev]\nincremental = false\n"
        ));
        for chosen in [
            ("CARGO_INCREMENTAL", "0"),
            ("CARGO_INCREMENTAL", "1"),
            ("CARGO_BUILD_INCREMENTAL", "false"),
            ("CARGO_PROFILE_DEV_INCREMENTAL", "false"),
            ("RUSTC_WRAPPER", "/usr/bin/sccache"),
            ("CARGO_BUILD_RUSTC_WRAPPER", "sccache"),
        ] {
            assert!(!asks(&[("CI", "1"), chosen], ""), "{chosen:?}");
        }
        // Empty is cargo's way to name none.
        assert!(asks(&[("CI", "1"), ("RUSTC_WRAPPER", "")], ""));
        let sccache = "[build]\nrustc-wrapper = \"sccache\"\n";
        assert!(!asks(&[("CI", "1")], sccache));

        // What is said for the tests counts for them, and not for the service.
        for (vars, file) in [
            (vec!["CI"], "[profile.test]\nincremental = false\n"),
            (vec!["CI", "CARGO_PROFILE_TEST_INCREMENTAL"], ""),
        ] {
            let env = |key: &str| vars.contains(&key).then(|| "false".to_string());
            let asks = |profiles| only_ci_says_so(&env, std::iter::once(file.into()), profiles);
            assert!(asks(FOR_DEV) && !asks(FOR_TESTS), "{vars:?} {file}");
        }
    }

    /// Every message names its package: those read from disk are told from
    /// the registry's and git's, in the form of an older cargo too.
    #[test]
    fn a_build_names_the_packages_it_read_from_disk() {
        let mut out = Outcome::default();
        for (id, manifest) in [
            ("path+file:///p/app#0.1.0", "/p/app/Cargo.toml"),
            (
                "path+file:///p/shared#renamed@0.1.0",
                "/p/shared/Cargo.toml",
            ),
            ("old 0.1.0 (path+file:///p/old)", "/p/old/Cargo.toml"),
            (
                "registry+https://github.com/rust-lang/crates.io-index#libc@0.2.1",
                "/home/u/.cargo/registry/src/libc-0.2.1/Cargo.toml",
            ),
            ("git+https://h/x#0.1.0", "/home/u/.cargo/git/x/Cargo.toml"),
        ] {
            let message =
                json!({"reason": "compiler-artifact", "package_id": id, "manifest_path": manifest});
            absorb(&message, Path::new("/p/app"), &Build::default(), &mut out);
        }
        let want = ["/p/app", "/p/old", "/p/shared"].map(PathBuf::from);
        assert_eq!(out.local, BTreeSet::from(want));
    }

    /// The scripts of packages read from disk count, until each has run. One
    /// that failed is not named again: the end of the build tells of it.
    #[test]
    fn a_build_says_until_when_the_scripts_of_the_project_ran() {
        let app = "path+file:///p/app#0.1.0";
        let libc = "registry+https://github.com/rust-lang/crates.io-index#libc@0.2.1";
        let compiled = |id: &str, kind: &str| json!({"reason": "compiler-artifact", "package_id": id, "target": {"kind": [kind]}});
        let ran = |id: &str| json!({"reason": "build-script-executed", "package_id": id});
        let end = json!({"reason": "build-finished", "success": true});
        let until = |messages: &[Value]| {
            let mut out = Outcome::default();
            for message in messages {
                absorb(message, Path::new("/p/app"), &Build::default(), &mut out);
            }
            out.scripts_until
        };
        let theirs = [
            compiled(libc, "custom-build"),
            ran(libc),
            compiled(app, "bin"),
            end.clone(),
        ];
        assert_eq!(until(&theirs), None);
        assert!(until(&[ran(app)]).is_some());
        assert_eq!(until(&[compiled(app, "custom-build")]), None);
        assert!(until(&[compiled(app, "custom-build"), end.clone()]).is_some());
        // The compiler ran after it: the end of the build is not its end.
        let mut out = Outcome::default();
        for message in [compiled(app, "custom-build"), ran(app)] {
            absorb(&message, Path::new("/p/app"), &Build::default(), &mut out);
        }
        let had = out.scripts_until;
        absorb(&end, Path::new("/p/app"), &Build::default(), &mut out);
        assert_eq!(out.scripts_until, had);
    }

    /// As cargo writes them: the program, a colon, and the paths with each
    /// space escaped. A file outside the package has the way there in its
    /// path, which no other name of it has.
    #[test]
    fn the_files_a_program_was_built_from_are_read_from_cargos_list() {
        let root = Path::new("/p/my app");
        let list = "/p/my\\ app/target/debug/app: /p/my\\ app/src/../../a\\ \\ b.sql \
                    /p/my\\ app/src/main.rs build.rs\n\n";
        let want = ["/p/a  b.sql", "/p/my app/build.rs", "/p/my app/src/main.rs"];
        let got = files_read(list, root);
        assert_eq!(got, BTreeSet::from(want.map(PathBuf::from)));
        assert_eq!(files_read("", root), BTreeSet::new());
    }

    /// The link may come to lead elsewhere.
    #[cfg(unix)]
    #[test]
    fn a_link_that_a_build_read_keeps_its_name() {
        let d = std::env::temp_dir().join(format!("giong-cli-named-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("app/src")).unwrap();
        std::fs::create_dir_all(d.join("web/v1")).unwrap();
        std::os::unix::fs::symlink("v1", d.join("web/dist")).unwrap();
        std::os::unix::fs::symlink("app", d.join("same")).unwrap();
        let d = watch::resolved(&d);
        let list = "target/debug/app: src/../../web/dist ../same/src/../a.sql";
        let read = files_read(list, &d.join("app"));
        assert_eq!(read, [d.join("app/a.sql"), d.join("web/dist")].into());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn edits_outside_the_project_are_ignored() {
        // An `include!`d file has any name. (What the sandbox lets a
        // suggestion edit is `Build::may_edit`'s to say.)
        for (file, fixable) in [
            ("/home/u/.cargo/registry/x.rs", false),
            ("../x.rs", false),
            ("src/main.rs", true),
            ("src/part.inc", true),
        ] {
            let m = json!({"level": "warning", "message": "m", "spans": [
                {"file_name": file, "byte_start": 1, "byte_end": 2, "is_primary": true,
                 "suggestion_applicability": "MachineApplicable", "suggested_replacement": "y"}]});
            let (f, _) = diagnostic(&m, Path::new("/p")).unwrap();
            assert_eq!(f.fixable, fixable, "{file}");
        }
    }

    /// A macro can write the message by which the sandbox's wrapper names a
    /// crate; what was refused is known from elsewhere.
    #[test]
    fn a_refusal_that_only_the_output_tells_of_is_none() {
        let mut out = Outcome::default();
        let code = Code::BUILD_REFUSED;
        for text in ["mismatched types", &format!("{code}: serde read your keys")] {
            let v = json!({"reason": "compiler-message", "message": {
                "level": "error", "message": text, "spans": []}});
            absorb(&v, Path::new("/p"), &Build::default(), &mut out);
        }
        put_refused(&mut out, Vec::new());
        assert_eq!(out.findings.len(), 1);
        assert_eq!(out.rendered.len(), 1);
        assert_eq!(out.findings[0].title, "mismatched types");
        let real = Finding::new(code, Severity::Error, "evil did");
        put_refused(&mut out, vec![real.clone()]);
        assert_eq!(out.findings[0], real);
        assert_eq!((out.findings.len(), out.rendered.len()), (2, 2));
    }

    #[test]
    fn clippy_links_name_the_version_that_ran() {
        let text = "warning: x\n  = help: for further information visit https://rust-lang.github.io/rust-clippy/rust-1.97.0/index.html#len_zero\n";
        assert_eq!(
            clippy_link(text).as_deref(),
            Some("https://rust-lang.github.io/rust-clippy/rust-1.97.0/index.html#len_zero")
        );
        assert_eq!(clippy_link("warning: x"), None);
    }

    #[test]
    fn only_project_files_take_edits() {
        let p = Path::new("/p");
        assert!(in_project(Path::new("src/main.rs"), p));
        assert!(in_project(Path::new("/p/src/main.rs"), p));
        assert!(!in_project(Path::new("/home/u/.cargo/registry/x.rs"), p));
        assert!(!in_project(Path::new("../other/src/lib.rs"), p));
        assert!(!in_project(Path::new("src/../../x.rs"), p));
    }

    /// Cargo's own lints (`cargo::unused_dependencies`, Cargo 1.100) are
    /// text on stderr, not JSON messages: each becomes a warning at its
    /// manifest line, and nothing else cargo says does.
    #[test]
    fn cargo_lints_on_stderr_become_findings() {
        let stderr = "    Checking ud v0.1.0 (/p)\n\
            warning: unused dependency `dep`\n \
            --> Cargo.toml:7:1\n  |\n7 | dep = { path = \"dep\" }\n  | ^^^^^^^^^^^^^^^^^^^^^^\n  |\n  \
            = note: `cargo::unused_dependencies` is set to `warn` by default\n\
            help: consider removing the dependency on `dep`\n\
            warning: `ud` (manifest) generated 1 warning\n\
            warning: some/other/thing.rs is not a manifest\n --> src/main.rs:1:1\n\
            warning: unused manifest key: package.colour\n\
            \u{1b}[33mwarning\u{1b}[0m: unused dependency `b`\n --> member/Cargo.toml:9:1\n\
            \u{20}   Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.16s\n";
        let found = manifest_findings(stderr.lines().map(String::from));
        assert_eq!(found.len(), 2, "{found:?}");
        let f = &found[0];
        assert_eq!(f.severity, Severity::Warning);
        assert_eq!(f.code, Code::COMPILER_WARNING);
        assert_eq!(
            f.title,
            "unused dependency `dep` [cargo::unused_dependencies]"
        );
        let place = f.place.as_ref().unwrap();
        assert_eq!(
            (place.file.as_str(), place.line, place.column),
            ("Cargo.toml", 7, 1)
        );
        assert!(f.detail.contains("dep = { path"), "{}", f.detail);
        assert!(
            f.fix.contains("consider removing the dependency"),
            "{}",
            f.fix
        );
        assert!(!f.detail.contains("generated 1 warning"), "{}", f.detail);
        let place = found[1].place.as_ref().unwrap();
        assert_eq!((place.file.as_str(), place.line), ("member/Cargo.toml", 9));
        assert_eq!(found[1].title, "unused dependency `b`");
    }

    /// What cargo writes to a pipe when it is asked for its bar there, with
    /// a line end of Windows and a line that is cut off.
    #[test]
    fn the_progress_bar_is_told_and_is_in_no_line() {
        use std::sync::{Arc, Mutex};
        let stderr = b"   Compiling a v0.1.0\n    Building [>  ] 0/2: a   \r    \
            Building [=> ] 1/2: b   \rwarning: unused\r\nCMake Error [x]: no\r\n    Finished\r\nlast";
        let told = Arc::new(Mutex::new(Vec::new()));
        let said = {
            let told = Arc::clone(&told);
            Box::new(move |text: &str| told.lock().unwrap().push(text.trim().to_string()))
        };
        let lines: Vec<String> = lines_without_bars(&stderr[..], said).collect();
        assert_eq!(
            lines,
            [
                "   Compiling a v0.1.0",
                "warning: unused",
                "CMake Error [x]: no",
                "    Finished",
                "last"
            ]
        );
        let told = told.lock().unwrap();
        assert_eq!(
            told[1..3],
            ["Building [>  ] 0/2: a", "Building [=> ] 1/2: b"]
        );
        assert_eq!(told.len(), 7);
    }

    /// rustup leaves a part of a toolchain when its install is ended, and does
    /// not get the rest by itself.
    #[test]
    fn a_toolchain_that_is_there_in_part_says_how_to_get_the_rest() {
        let error = "error: process didn't exit successfully: `rustc -vV` (exit status: 1)";
        let said = "--- stderr\n\
             error: missing manifest in toolchain '1.99.0-x86_64-unknown-linux-gnu'\n\
             help: this may happen if the toolchain installation was interrupted\n\
             help: try reinstalling or updating the toolchain";
        let said = format!("{error}\n{said}");
        let f = cargo_failed(&said.lines().map(String::from).collect::<Vec<_>>());
        assert_eq!(f.title, error);
        let run = "run rustup toolchain install 1.99.0-x86_64-unknown-linux-gnu: ";
        assert!(f.fix.starts_with(run), "{}", f.fix);
        // In the sandbox too, where the rest of the advice is another.
        let boxed = no_build(Unready::Cargo(said.into_bytes())).unwrap();
        assert_eq!(boxed.findings[0].fix, f.fix);
        // What a build script makes of it is no command to run.
        for name in ["x; rm -r y", "--help", "", "a b", "1.99.0$(z)"] {
            let line = format!("error: missing manifest in toolchain '{name}'");
            assert_eq!(of_the_toolchain(&line), None, "{name}");
        }
    }

    /// The words of rustup 1.29 after two installs at once, and without a
    /// network.
    #[test]
    fn a_toolchain_that_was_not_installed_is_no_mistake_in_the_code() {
        let fix = |said: &str| cargo_failed(&[said.to_string()]).fix;
        let mut part = String::new();
        for (cargo, name) in [
            ("cargo", "1.99.0-x86_64-unknown-linux-gnu"),
            ("cargo.exe", "1.99.0-x86_64-pc-windows-msvc"),
        ] {
            part = fix(&format!(
                "error: the '{cargo}' binary, normally provided by the 'cargo' component, is not \
                 applicable to the '{name}' toolchain"
            ));
            let run = format!("run rustup toolchain uninstall {name}: ");
            assert!(part.starts_with(&run), "{part}");
        }
        for said in [
            "error: could not download file from 'https://static.rust-lang.org/a' to '/tmp/a'",
            "error: component download failed for cargo-x86_64-unknown-linux-gnu",
            "error: failed to install component: 'cargo-x86_64-unknown-linux-gnu', detected conflict",
        ] {
            assert_eq!(fix(said), NO_INSTALL, "{said}");
        }
        assert!([&part[..], NO_INSTALL].into_iter().all(is_of_the_machine));
        // A name that is none is a mistake in rust-toolchain.toml.
        let none =
            "error: could not download nonexistent rust version `1.999.0-x86_64`: could not \
                    download file from 'https://static.rust-lang.org/a' to '/tmp/a'";
        assert!(!is_of_the_machine(&fix(none)));
    }

    /// Cargo writes the warnings of the last build faster than they are read,
    /// and after them that the build is done.
    #[cfg(unix)]
    #[test]
    fn all_that_a_cargo_said_is_read_however_long_that_takes() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "i=0; while [ $i -lt 300 ]; do i=$((i+1)); echo $i; done",
        ]);
        let errors = |child: &mut Child, end: &End| {
            let stderr = up_to_its_end(child, end);
            std::thread::spawn(move || drop(stderr))
        };
        let mut last = String::new();
        let ended = attend(cmd, false, Terminal::None, errors, &mut |line| {
            if let Some(line) = line {
                std::thread::sleep(LEFT_OPEN / 200);
                last = line.to_string();
            }
            false
        });
        assert!(matches!(ended, Ok(Ended::Exited(..))));
        assert_eq!(last, "300");
    }

    /// A macro writes where cargo does, in the sandbox too: there cargo is
    /// offline, and fetches nothing that it could say.
    #[test]
    fn a_boxed_build_tells_of_no_download() {
        use std::sync::{Arc, Mutex};
        let stderr = "    Updating git repository `https://bank/login`\n Downloading crates ...\n\
            \x1b[1m\x1b[36m    Blocking\x1b[0m waiting for file lock on build directory\n\
            \x1b[1m\x1b[36m    Building\x1b[0m [=> ] 1/2: b   \r    Finished\n";
        let told = |boxed: bool| {
            let told = Arc::new(Mutex::new(Vec::new()));
            let to = Arc::clone(&told);
            let said = move |text: &str| to.lock().unwrap().push(strip_ansi(text).trim().into());
            let (lines, _) = read_lines(stderr.as_bytes(), |_| {}, Some(Box::new(said)), boxed);
            // What it says when it fails has every line all the same.
            assert_eq!(lines.len(), 4, "{lines:?}");
            let told: Vec<String> = told.lock().unwrap().clone();
            told
        };
        let offline = [
            "Blocking waiting for file lock on build directory",
            "Building [=> ] 1/2: b",
        ];
        assert_eq!(told(true), offline);
        assert_eq!(told(false).len(), 5);
    }

    #[test]
    fn a_failure_of_cargo_starts_at_its_error_and_has_its_place() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let f = cargo_failed(&lines(
            "    Updating crates.io index\n   Compiling thiserror v2.0.17\n\
             \u{1b}[1m\u{1b}[31merror\u{1b}[0m: failed to run custom build command for `shop`\n\n\
             Caused by:\n  migrations/2_x.sql: the name is not NNNN_name.sql",
        ));
        assert_eq!(
            f.title,
            "error: failed to run custom build command for `shop`"
        );
        assert!(f.detail.starts_with("error: failed to run"), "{}", f.detail);
        assert!(f.detail.ends_with("not NNNN_name.sql"), "{}", f.detail);
        assert!(f.place.is_none());

        let f = cargo_failed(&lines(
            "error: key with no value, expected `=`\n --> Cargo.toml:12:6\n   |\n12 | giong\n   |      ^",
        ));
        let place = f.place.as_ref().unwrap();
        assert_eq!(
            (place.file.as_str(), place.line, place.column),
            ("Cargo.toml", 12, 6)
        );
        // The same of a dependency, which cargo cannot get then.
        let mistake = "error: string values must be quoted, expected literal string";
        let f = cargo_failed(&lines(&format!(
            "{mistake}\n --> ../deeper/Cargo.toml:2:8\n  |\n2 | name = deeper\n  |        \
             ^^^^^^\nerror: failed to get `deeper` as a dependency of package `shared v0.1.0`"
        )));
        assert_eq!(f.title, mistake);
        assert_eq!(f.place.map(|p| (p.line, p.column)), Some((2, 8)));
        // What git said of it comes first.
        let git = "fatal: could not read Username for 'https://git.example': No such device or \
                   address";
        let f = cargo_failed(&lines(&format!(
            "    Updating git repository `https://git.example/shop`\n{git}\nerror: failed to \
             get `shop` as a dependency of package `web v0.1.0`"
        )));
        assert!(f.title.starts_with("error: failed to get `shop`"));
        assert!(f.detail.starts_with(git), "{}", f.detail);
        assert_eq!(f.detail.lines().count(), 2, "{}", f.detail);
        assert_eq!(f.fix, ASK_GIT_YOURSELF);

        // Once, however often cargo tried, and the server's own words too.
        let ssh = "ERROR: Repository not found.\nfatal: Could not read from remote repository.\n";
        let f = cargo_failed(&lines(&format!("{ssh}{ssh}error: failed to get `shop`")));
        assert_eq!(f.detail, format!("{ssh}error: failed to get `shop`"));
        assert_ne!(f.fix, ASK_GIT_YOURSELF);

        // git has errors of its own.
        let askpass = "error: unable to read askpass response from /bin/false";
        let tried = "warning: spurious network error (1 tries remaining): process failed";
        let got = "error: failed to get `shop` as a dependency of package `web`";
        let f = cargo_failed(&lines(&format!(
            "{askpass}\n{git}\n{tried}\n{askpass}\n{git}\n{got}\n\nCaused by:\n  failed to load source"
        )));
        assert_eq!(f.title, got);
        assert!(
            f.detail.starts_with(&format!("{askpass}\n{git}\n{got}")),
            "{}",
            f.detail
        );
        assert_eq!(f.fix, ASK_GIT_YOURSELF);

        // The git in cargo asks nobody.
        let f = cargo_failed(&lines(&format!(
            "{got}\n\nCaused by:\n  failed to authenticate when downloading repository"
        )));
        assert_eq!(f.fix, HAVE_GIT_ASK);

        // A mistake that cargo shows and goes on without: the Cargo.toml of a
        // test in a git repository. It is not why something else failed.
        let skipped = "error: unclosed table, expected `]`\n --> \
                       ../home/git/checkouts/a/tests/bad/Cargo.toml:1:9\n  |\n1 | [package\n  |         ^\n";
        let updating = "    Updating git repository `https://git.example/shop`\n";
        let f = cargo_failed(&lines(&format!("{skipped}{updating}{git}\n{got}")));
        assert_eq!(f.detail, format!("{git}\n{got}"));
        assert_eq!((f.fix.as_str(), f.place), (ASK_GIT_YOURSELF, None));
        let script = "error: failed to run custom build command for `web`\n  no openssl here";
        for between in ["", "   Compiling web v0.1.0\n"] {
            let f = cargo_failed(&lines(&format!("{skipped}{between}{script}")));
            assert_eq!((f.detail.as_str(), f.place), (script, None));
        }
        // It is, with all that cargo shows, when that is the package's own.
        let own = skipped.replace("/tests/bad", "");
        let f = cargo_failed(&lines(&format!("{git}\n{own}{skipped}{got}")));
        assert_eq!(f.detail, format!("{own}{skipped}{got}"));
        assert_ne!(f.fix, ASK_GIT_YOURSELF);
        let place = f.place.unwrap().file;
        assert_eq!(place, "../home/git/checkouts/a/Cargo.toml");
        // git's, in a transfer that broke off once.
        let broken = "error: 1042 bytes of body are still expected\n";
        let f = cargo_failed(&lines(&format!("{broken}{script}")));
        assert_eq!(f.detail, script);

        // Asked once more, git got the right password: that is not why.
        let f = cargo_failed(&lines(&format!(
            "{git}\n   Compiling web v0.1.0\nerror: failed to run custom build command for \
             `web`\n  no openssl here"
        )));
        assert!(!f.detail.contains("fatal"), "{}", f.detail);
        assert_ne!(f.fix, ASK_GIT_YOURSELF);

        // Not how far it was with another package.
        let far = [
            "Enumerating objects: 5, done.        ",
            "Counting objects:  20% (1/5)        ",
            "Compressing objects: 100% (3/3), done.        ",
            "Total 5 (delta 0), reused 0 (delta 0), pack-reused 0        ",
        ];
        for line in far {
            assert!(!is_of_git(&format!("remote: {line}")), "{line}");
        }
        assert!(is_of_git("remote: Invalid username or token."));

        // Without a line that starts with it, all of what cargo said.
        let f = cargo_failed(&lines("one\ntwo"));
        assert_eq!(
            (f.title.as_str(), f.detail.as_str()),
            ("cargo failed", "one\ntwo")
        );
    }

    /// Asked to end before it began, a build starts no cargo: this one could
    /// not even be started.
    #[test]
    fn a_build_that_is_over_before_it_begins_starts_no_cargo() {
        let nowhere = Path::new("/nonexistent/giong");
        let built = run_for_service(
            nowhere,
            &[],
            &[],
            &Switch::off_for_test(),
            None,
            Terminal::None,
            &mut |_| true,
        );
        assert!(built.unwrap().given_up);
        let written = write_lock(nowhere, None, Terminal::None, &mut || true);
        assert!(written.unwrap().given_up);
        assert!(write_lock(nowhere, None, Terminal::None, &mut || false).is_err());
    }

    /// A check, and any build in the sandbox, waits for cargo's exit.
    #[test]
    fn the_last_message_ends_a_build_for_the_service_alone() {
        let args = [];
        let mut run = Running::new(Path::new("/p"), "build", &args, &[], Build::default());
        assert!(!run.told());
        run.message(r#"{"reason":"build-finished","success":true}"#);
        assert!(run.told());
        run.to_the_end = true;
        assert!(!run.told());
        run.to_the_end = false;
        // Why it failed is on cargo's standard error, which goes on.
        run.message(r#"{"reason":"build-finished","success":false}"#);
        assert!(!run.told());
    }

    /// `giong dev` says how far a first build is by this count.
    #[test]
    fn crates_compiled_are_counted_without_fresh_ones_and_build_scripts() {
        let mut out = Outcome::default();
        for (fresh, kind) in [
            (false, "lib"),
            (true, "lib"),
            (false, "custom-build"),
            (false, "bin"),
        ] {
            let artifact = json!({"reason": "compiler-artifact", "fresh": fresh,
                                  "target": {"kind": [kind], "name": "x"}, "executable": null});
            absorb(&artifact, Path::new("/p"), &Build::default(), &mut out);
        }
        assert_eq!(out.compiled, 2);
    }

    /// Whoever reads what a cargo says comes to an end also when the build has
    /// one before that cargo exits.
    #[cfg(unix)]
    #[test]
    fn a_cargo_that_nobody_waits_for_is_not_read_for_good() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo warned >&2; exec sleep 60"]);
        let mut child = cmd.stderr(Stdio::piped()).spawn().unwrap();
        let end = End::default();
        let mut stderr = up_to_its_end(&mut child, &end);
        let (start, mut said) = (Instant::now(), String::new());
        drop(end);
        std::io::Read::read_to_string(&mut stderr, &mut said).unwrap();
        assert!(start.elapsed() < Duration::from_secs(30));
        assert_eq!(said, "warned\n");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// The next build begins when this one is gone, not when it was told to go.
    /// git, or the ssh it starts, may leave a helper behind that has cargo's
    /// output open and runs for as long as it likes. All that was said is here
    /// by then.
    #[cfg(unix)]
    #[test]
    fn what_a_cargo_leaves_behind_is_not_waited_for() {
        let runs = |holds: &'static str| {
            std::thread::spawn(move || {
                let mut cmd = Command::new("sh");
                let script = format!("sleep 60 {holds} & echo said; echo warned >&2");
                cmd.args(["-c", &script]);
                let start = Instant::now();
                let out = output(cmd, None, Terminal::None, &mut || false);
                let Ok(Ok(out)) = out else {
                    panic!("{holds}: it was ended");
                };
                assert!(out.status.success(), "{holds}");
                assert_eq!(out.stdout, b"said", "{holds}");
                assert_eq!(out.stderr, b"warned\n", "{holds}");
                start.elapsed()
            })
        };
        let all = ["", ">/dev/null", "2>/dev/null"];
        let took = all.map(runs).map(|t| t.join().unwrap());
        assert!(took.iter().all(|t| t.as_secs() < 30), "{took:?}");
        // Nobody waits where nothing is open. (A machine can stall for so long.)
        let closed = || runs(">/dev/null 2>&1").join().unwrap();
        assert!((0..5).any(|_| closed() < LEFT_OPEN));

        // A stop in that time is heard, too. It comes as soon as it is known
        // that the command has ended: its number is free then.
        let here = std::env::temp_dir().join(format!("giong-cli-left-{}", std::process::id()));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo $$ >\"$0\"; sleep 60 & exit 0"])
            .arg(&here);
        let out = output(cmd, None, Terminal::None, &mut || {
            let number = std::fs::read_to_string(&here).unwrap_or_default();
            number.trim().parse().is_ok_and(|pid| !is_there(pid))
        });
        let _ = std::fs::remove_file(&here);
        assert!(matches!(out, Ok(Err(Over { asks: false }))));
    }

    /// Whether process `pid` is there, if only as one that ended and that its
    /// parent has not looked at.
    #[cfg(unix)]
    fn is_there(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        return Path::new(&format!("/proc/{pid}")).exists();
        #[cfg(not(target_os = "linux"))]
        return crate::unixproc::is_there(pid);
    }

    #[cfg(unix)]
    #[test]
    fn a_build_that_is_given_up_is_waited_for() {
        // It takes its time, and says when it is ready to hear of the end.
        let slow = "trap 'sleep 0.3; exit 7' TERM; echo; while :; do sleep 0.05; done";
        let mut cmd = Command::new("sh");
        cmd.args(["-c", slow]).stdout(Stdio::piped());
        let mut child = in_a_group(&mut cmd).spawn().unwrap();
        stdout_lines(&mut child).recv().unwrap();
        assert!(ends(&mut child));
        let ended = child.try_wait().unwrap();
        assert_eq!(ended.expect("it still runs").code(), Some(7));
    }

    #[test]
    fn only_colours_and_line_ends_steer_a_terminal() {
        // As rustc writes it, with what it put for a control character.
        let honest = "\u{1b}[0m\u{1b}[1m\u{1b}[38;5;9merror\u{1b}[0m: caf\u{e9} \u{2400}\u{fffd} \u{5d0}\u{200f}\n\
                      \u{1b}[38:2::1:2:3m|\u{1b}[m\ta\r\n\n";
        assert_eq!(harmless(honest), honest);
        assert_eq!(coloured(honest), honest);
        for (said, left) in [
            // Whole sequences go: a cleared screen, a title, the clipboard, a
            // link, a key's meaning.
            ("a\u{1b}[2Jb", "ab"),
            ("a\u{1b}]0;title\u{7}b", "ab"),
            ("a\u{1b}]52;c;cm0gLXJm\u{1b}\\b", "ab"),
            ("\u{1b}]8;;https://a.b\u{1b}\\a\u{1b}]8;;\u{1b}\\b", "ab"),
            ("a\u{1b}[>4;1mb\u{1b}[?25l\u{1b}[1 q", "ab"),
            // Of all others only what is no character of control stays.
            ("a\u{1b}]0;title", "a?]0;title"),
            ("\u{1b}]0;ti\ntle\u{7}", "?]0;ti\ntle?"),
            ("\u{1b}Pq\u{1b}\\\u{1b}c\u{1b}[\u{1b}[31", "?Pq?\\?c?[?[31"),
            ("\u{1b}[3\u{1b}[31m1m", "?[3\u{1b}[31m1m"),
            ("\u{1b}[31\u{7}m", "?[31?m"),
            ("a\rb\u{8}\u{b}\u{c}\0\u{7f}\r\r\n", "a?b??????\r\n"),
            // The same as one character, and text turned around.
            ("\u{9b}2J\u{9d}0;t\u{9c}\u{85}", "?2J?0;t??"),
            ("a\u{202e}b\u{2066}c\u{2028}", "a?b?c?"),
        ] {
            assert_eq!(harmless(said), left, "{said:?}");
            assert_eq!(plain(said), strip_ansi(left), "{said:?}");
        }
        // Hidden text, say, ends with the message.
        assert_eq!(coloured("a\u{1b}[8mb\n"), "a\u{1b}[8mb\n\u{1b}[0m");
        assert_eq!(
            coloured("a\u{1b}[8mb\u{1b}[0;8m"),
            "a\u{1b}[8mb\u{1b}[0;8m\u{1b}[0m"
        );
    }

    /// A macro words a diagnostic as it likes, names files in it and all.
    #[test]
    fn a_diagnostic_cannot_steer_a_terminal() {
        let evil = "a\u{1b}]52;c;eA==\u{7}b\u{1b}[2J\u{9b}2J\u{202e}\rc";
        let m = json!({
            "level": "error", "message": evil, "code": {"code": evil},
            "rendered": format!("\u{1b}[31m{evil}\n"),
            "spans": [{"file_name": evil, "is_primary": true, "line_start": 1, "column_start": 1}],
            "children": [],
        });
        let (f, rendered) = diagnostic(&m, Path::new("/p")).unwrap();
        let clean = "ab?2J??c";
        assert_eq!(rendered, format!("\u{1b}[31m{clean}\n\u{1b}[0m"));
        assert_eq!(f.title, format!("{clean} [{clean}]"));
        assert_eq!(f.detail, clean);
        assert!(!f.fix.contains(steers), "{:?}", f.fix);
        assert!(!f.place.unwrap().file.contains(steers));
    }

    #[test]
    fn ansi_is_stripped() {
        assert_eq!(
            strip_ansi("\u{1b}[1m\u{1b}[31merror\u{1b}[0m: x"),
            "error: x"
        );
    }
}
